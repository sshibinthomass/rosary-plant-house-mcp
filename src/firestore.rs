//! Firestore REST client, full Value codec, service-account OAuth2 JWT auth, and `FakeBackend`.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64ct::{Base64UrlUnpadded, Encoding};
use chrono::Utc;
use rsa::pkcs1v15::SigningKey;
use rsa::pkcs8::DecodePrivateKey;
use rsa::signature::{SignatureEncoding, Signer};
use rsa::RsaPrivateKey;
use serde::Deserialize;
use serde_json::{json, Map, Number, Value};
use sha2::Sha256;

use crate::config::warn_if_insecure_permissions;
use crate::error::{Error, Result};

const DEFAULT_TOKEN_URI: &str = "https://oauth2.googleapis.com/token";
const DATASTORE_SCOPE: &str = "https://www.googleapis.com/auth/datastore";
const TOKEN_REFRESH_SKEW_SECS: u64 = 60;
const LIST_PAGE_SIZE: usize = 300;
const HTTP_TIMEOUT_SECS: u64 = 30;

/// Plain JSON field map representing a Firestore document's fields.
pub type DocFields = Map<String, Value>;

/// A document returned from Firestore with its document ID and decoded fields.
#[derive(Debug, Clone, PartialEq)]
pub struct StoredDoc {
    /// Firestore document ID (last segment of the resource name).
    pub id: String,
    /// Decoded plain JSON fields.
    pub fields: DocFields,
}

/// Abstract Firestore backend so `api.rs` runs identically against REST or [`FakeBackend`].
pub trait FirestoreBackend: Send + Sync {
    /// Return the active Firebase project ID.
    fn project_id(&self) -> &str;

    /// Fetch a single document, returning `None` if it does not exist.
    fn get_doc(&self, collection: &str, id: &str) -> Result<Option<DocFields>>;

    /// List all documents in a collection.
    fn list_collection(&self, collection: &str) -> Result<Vec<StoredDoc>>;

    /// Create a new document at `collection/id` with precondition `exists=false`.
    fn create_doc(&self, collection: &str, id: &str, fields: &DocFields) -> Result<()>;

    /// Patch an existing document with precondition `exists=true` and `updateMask.fieldPaths`.
    fn update_doc(
        &self,
        collection: &str,
        id: &str,
        fields: &DocFields,
        field_paths: &[String],
    ) -> Result<()>;

    /// Delete a document at `collection/id`.
    fn delete_doc(&self, collection: &str, id: &str) -> Result<()>;

    /// Run a simple equality query (`field == value`) on a collection.
    fn query_eq(
        &self,
        collection: &str,
        field: &str,
        value: &Value,
        limit: usize,
    ) -> Result<Vec<StoredDoc>>;
}

// ---------------------------------------------------------------------------
// Full Firestore Value codec
// ---------------------------------------------------------------------------

/// Encode a plain JSON value into a Firestore REST `Value` object.
///
/// JSON integers encode as `integerValue` (stringified); floats encode as `doubleValue`.
/// Tagged objects with `$firestoreType` restore `bytes`, `reference`, `geoPoint`,
/// `timestamp`, and special `double` values (`NaN`, `Infinity`, `-Infinity`).
pub fn encode_value(value: &Value) -> Value {
    match value {
        Value::Null => json!({ "nullValue": null }),
        Value::Bool(b) => json!({ "booleanValue": b }),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                json!({ "integerValue": i.to_string() })
            } else if let Some(u) = n.as_u64() {
                json!({ "integerValue": u.to_string() })
            } else if let Some(f) = n.as_f64() {
                json!({ "doubleValue": f })
            } else {
                json!({ "doubleValue": 0.0 })
            }
        }
        Value::String(s) => json!({ "stringValue": s }),
        Value::Array(items) => {
            let encoded: Vec<Value> = items.iter().map(encode_value).collect();
            json!({ "arrayValue": { "values": encoded } })
        }
        Value::Object(map) => {
            if let Some(tag) = map.get("$firestoreType").and_then(Value::as_str) {
                match tag {
                    "bytes" => {
                        if let Some(v) = map.get("value").and_then(Value::as_str) {
                            return json!({ "bytesValue": v });
                        }
                    }
                    "reference" => {
                        if let Some(v) = map.get("value").and_then(Value::as_str) {
                            return json!({ "referenceValue": v });
                        }
                    }
                    "geoPoint" => {
                        let lat = map.get("latitude").and_then(Value::as_f64).unwrap_or(0.0);
                        let lng = map.get("longitude").and_then(Value::as_f64).unwrap_or(0.0);
                        return json!({ "geoPointValue": { "latitude": lat, "longitude": lng } });
                    }
                    "timestamp" => {
                        if let Some(v) = map.get("value").and_then(Value::as_str) {
                            return json!({ "timestampValue": v });
                        }
                    }
                    "double" => {
                        if let Some(v) = map.get("value").and_then(Value::as_str) {
                            return json!({ "doubleValue": v });
                        }
                    }
                    _ => {}
                }
            }
            let encoded_fields = encode_fields(map);
            json!({ "mapValue": { "fields": encoded_fields } })
        }
    }
}

/// Encode a plain JSON map into a Firestore REST `fields` object.
pub fn encode_fields(fields: &DocFields) -> Map<String, Value> {
    let mut out = Map::new();
    for (k, v) in fields {
        out.insert(k.clone(), encode_value(v));
    }
    out
}

/// Decode a Firestore REST `Value` object into a plain JSON value.
///
/// `timestampValue` decodes to an RFC3339 string. `bytesValue`, `referenceValue`,
/// `geoPointValue`, and non-finite `doubleValue` (`NaN`, `Infinity`, `-Infinity`)
/// decode as tagged objects with `$firestoreType`.
pub fn decode_value(raw: &Value) -> Result<Value> {
    let obj = raw
        .as_object()
        .ok_or_else(|| Error::Firestore("expected Firestore Value object".to_string()))?;

    if obj.contains_key("nullValue") {
        return Ok(Value::Null);
    }
    if let Some(v) = obj.get("booleanValue") {
        let b = v
            .as_bool()
            .ok_or_else(|| Error::Firestore("booleanValue must be a boolean".to_string()))?;
        return Ok(Value::Bool(b));
    }
    if let Some(v) = obj.get("integerValue") {
        let parsed = if let Some(s) = v.as_str() {
            s.parse::<i64>()
                .map_err(|_| Error::Firestore(format!("invalid integerValue: {s}")))?
        } else if let Some(i) = v.as_i64() {
            i
        } else {
            return Err(Error::Firestore(
                "integerValue must be a string or integer".to_string(),
            ));
        };
        return Ok(Value::Number(Number::from(parsed)));
    }
    if let Some(v) = obj.get("doubleValue") {
        if let Some(s) = v.as_str() {
            return match s {
                "NaN" | "Infinity" | "-Infinity" => Ok(json!({
                    "$firestoreType": "double",
                    "value": s
                })),
                other => {
                    let f = other
                        .parse::<f64>()
                        .map_err(|_| Error::Firestore(format!("invalid doubleValue: {other}")))?;
                    if f.is_finite() {
                        Number::from_f64(f).map(Value::Number).ok_or_else(|| {
                            Error::Firestore(format!("unrepresentable doubleValue: {other}"))
                        })
                    } else {
                        Ok(json!({
                            "$firestoreType": "double",
                            "value": if f.is_nan() { "NaN" } else if f.is_sign_negative() { "-Infinity" } else { "Infinity" }
                        }))
                    }
                }
            };
        }
        if let Some(f) = v.as_f64() {
            return Number::from_f64(f).map(Value::Number).ok_or_else(|| {
                Error::Firestore("doubleValue is not a finite JSON number".to_string())
            });
        }
        return Err(Error::Firestore(
            "doubleValue must be a number or string".to_string(),
        ));
    }
    if let Some(v) = obj.get("stringValue") {
        let s = v
            .as_str()
            .ok_or_else(|| Error::Firestore("stringValue must be a string".to_string()))?;
        return Ok(Value::String(s.to_string()));
    }
    if let Some(v) = obj.get("timestampValue") {
        let s = v
            .as_str()
            .ok_or_else(|| Error::Firestore("timestampValue must be a string".to_string()))?;
        return Ok(Value::String(s.to_string()));
    }
    if let Some(v) = obj.get("arrayValue") {
        let arr = v
            .as_object()
            .and_then(|o| o.get("values"))
            .and_then(Value::as_array);
        let mut out = Vec::new();
        if let Some(items) = arr {
            for item in items {
                out.push(decode_value(item)?);
            }
        }
        return Ok(Value::Array(out));
    }
    if let Some(v) = obj.get("mapValue") {
        let fields = v
            .as_object()
            .and_then(|o| o.get("fields"))
            .and_then(Value::as_object);
        let mut out = Map::new();
        if let Some(f) = fields {
            for (k, fv) in f {
                out.insert(k.clone(), decode_value(fv)?);
            }
        }
        return Ok(Value::Object(out));
    }
    if let Some(v) = obj.get("bytesValue") {
        let s = v
            .as_str()
            .ok_or_else(|| Error::Firestore("bytesValue must be a base64 string".to_string()))?;
        return Ok(json!({
            "$firestoreType": "bytes",
            "value": s
        }));
    }
    if let Some(v) = obj.get("referenceValue") {
        let s = v
            .as_str()
            .ok_or_else(|| Error::Firestore("referenceValue must be a string".to_string()))?;
        return Ok(json!({
            "$firestoreType": "reference",
            "value": s
        }));
    }
    if let Some(v) = obj.get("geoPointValue") {
        let gp = v
            .as_object()
            .ok_or_else(|| Error::Firestore("geoPointValue must be an object".to_string()))?;
        let lat = gp.get("latitude").and_then(Value::as_f64).unwrap_or(0.0);
        let lng = gp.get("longitude").and_then(Value::as_f64).unwrap_or(0.0);
        return Ok(json!({
            "$firestoreType": "geoPoint",
            "latitude": lat,
            "longitude": lng
        }));
    }

    Err(Error::Firestore(format!(
        "unsupported Firestore Value variant with keys: {:?}",
        obj.keys().collect::<Vec<_>>()
    )))
}

/// Decode a Firestore REST `fields` object into a plain JSON map.
pub fn decode_fields(fields: &Map<String, Value>) -> Result<DocFields> {
    let mut out = Map::new();
    for (k, v) in fields {
        out.insert(k.clone(), decode_value(v)?);
    }
    Ok(out)
}

fn extract_doc_id(name: &str) -> String {
    name.rsplit('/').next().unwrap_or(name).to_string()
}

fn decode_document_json(doc: &Value) -> Result<StoredDoc> {
    let name = doc
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| Error::Firestore("Firestore document missing name field".to_string()))?;
    let id = extract_doc_id(name);
    let fields = match doc.get("fields").and_then(Value::as_object) {
        Some(f) => decode_fields(f)?,
        None => Map::new(),
    };
    Ok(StoredDoc { id, fields })
}

// ---------------------------------------------------------------------------
// Service Account OAuth2 JWT
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct ServiceAccountKey {
    project_id: Option<String>,
    client_email: String,
    private_key: String,
    token_uri: Option<String>,
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    expires_in: Option<u64>,
}

struct CachedToken {
    access_token: String,
    refresh_at: Instant,
}

struct TokenProvider {
    client_email: String,
    token_uri: String,
    signing_key: SigningKey<Sha256>,
    cached: Mutex<Option<CachedToken>>,
    client: reqwest::blocking::Client,
}

impl TokenProvider {
    fn from_key(key: &ServiceAccountKey, client: reqwest::blocking::Client) -> Result<Self> {
        let rsa_key = RsaPrivateKey::from_pkcs8_pem(&key.private_key).map_err(|_| {
            Error::Auth("failed to parse service-account private_key (expected PKCS#8 PEM)".into())
        })?;
        let signing_key = SigningKey::<Sha256>::new(rsa_key);
        let token_uri = key
            .token_uri
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(DEFAULT_TOKEN_URI)
            .to_string();

        Ok(Self {
            client_email: key.client_email.clone(),
            token_uri,
            signing_key,
            cached: Mutex::new(None),
            client,
        })
    }

    fn access_token(&self) -> Result<String> {
        {
            let guard = self.cached.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(tok) = guard.as_ref() {
                if Instant::now() < tok.refresh_at {
                    return Ok(tok.access_token.clone());
                }
            }
        }

        let jwt = self.sign_jwt()?;
        let (status, text) = send_request(
            "OAuth2 token exchange",
            self.client.post(&self.token_uri).form(&[
                ("grant_type", "urn:ietf:params:oauth:grant-type:jwt-bearer"),
                ("assertion", jwt.as_str()),
            ]),
        )?;
        if status != 200 {
            return Err(map_http_error("OAuth2 token exchange", status, &text));
        }
        let body: TokenResponse = serde_json::from_str(&text)
            .map_err(|err| Error::Auth(format!("invalid OAuth2 token response: {err}")))?;
        let ttl = body
            .expires_in
            .unwrap_or(3600)
            .saturating_sub(TOKEN_REFRESH_SKEW_SECS);
        let access_token = body.access_token;

        let mut guard = self.cached.lock().unwrap_or_else(|e| e.into_inner());
        *guard = Some(CachedToken {
            access_token: access_token.clone(),
            refresh_at: Instant::now() + Duration::from_secs(ttl),
        });
        Ok(access_token)
    }

    fn sign_jwt(&self) -> Result<String> {
        let now = Utc::now().timestamp();
        let header = json!({
            "alg": "RS256",
            "typ": "JWT"
        });
        let claims = json!({
            "iss": self.client_email,
            "scope": DATASTORE_SCOPE,
            "aud": self.token_uri,
            "iat": now,
            "exp": now + 3600
        });
        let header_b64 =
            Base64UrlUnpadded::encode_string(serde_json::to_string(&header)?.as_bytes());
        let claims_b64 =
            Base64UrlUnpadded::encode_string(serde_json::to_string(&claims)?.as_bytes());
        let signing_input = format!("{header_b64}.{claims_b64}");
        let sig = self.signing_key.sign(signing_input.as_bytes());
        let sig_b64 = Base64UrlUnpadded::encode_string(&sig.to_bytes());
        Ok(format!("{signing_input}.{sig_b64}"))
    }
}

// ---------------------------------------------------------------------------
// Production Firestore REST client
// ---------------------------------------------------------------------------

/// Production Firestore REST v1 client authenticated with a Google service account.
pub struct FirestoreRestClient {
    project_id: String,
    base_url: String,
    token_provider: TokenProvider,
    client: reqwest::blocking::Client,
}

impl FirestoreRestClient {
    /// Load credentials from `credentials_path` and construct a client.
    pub fn from_credentials_file(
        credentials_path: &Path,
        project_id_override: Option<&str>,
    ) -> Result<Self> {
        warn_if_insecure_permissions(credentials_path);
        let raw = std::fs::read_to_string(credentials_path).map_err(|err| {
            Error::Config(format!(
                "failed to read credentials file '{}': {}",
                credentials_path.display(),
                err.kind()
            ))
        })?;
        let key: ServiceAccountKey = serde_json::from_str(&raw).map_err(|_| {
            Error::Config("failed to parse service-account credentials JSON".to_string())
        })?;

        let project_id = project_id_override
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or(key.project_id.clone())
            .ok_or_else(|| {
                Error::Config(
                    "project_id missing from credentials JSON and ROSARY_FIREBASE_PROJECT_ID is unset"
                        .to_string(),
                )
            })?;

        let client = build_http_client()?;
        let token_provider = TokenProvider::from_key(&key, client.clone())?;
        let base_url = format!(
            "https://firestore.googleapis.com/v1/projects/{}/databases/(default)/documents",
            encode_path_segment(&project_id)
        );

        Ok(Self {
            project_id,
            base_url,
            token_provider,
            client,
        })
    }

    fn auth_header(&self) -> Result<String> {
        Ok(format!("Bearer {}", self.token_provider.access_token()?))
    }

    fn doc_url(&self, collection: &str, id: &str) -> String {
        format!(
            "{}/{}/{}",
            self.base_url,
            encode_path_segment(collection),
            encode_path_segment(id)
        )
    }
}

impl FirestoreBackend for FirestoreRestClient {
    fn project_id(&self) -> &str {
        &self.project_id
    }

    fn get_doc(&self, collection: &str, id: &str) -> Result<Option<DocFields>> {
        let auth = self.auth_header()?;
        let url = self.doc_url(collection, id);
        let (status, text) = send_request(
            "Firestore GET",
            self.client.get(&url).header("Authorization", &auth),
        )?;
        if status == 404 {
            return Ok(None);
        }
        if status != 200 {
            return Err(map_http_error("Firestore GET", status, &text));
        }
        let body: Value = serde_json::from_str(&text)
            .map_err(|err| Error::Firestore(format!("invalid JSON from GET: {err}")))?;
        let doc = decode_document_json(&body)?;
        Ok(Some(doc.fields))
    }

    fn list_collection(&self, collection: &str) -> Result<Vec<StoredDoc>> {
        let mut results = Vec::new();
        let mut page_token: Option<String> = None;

        loop {
            let auth = self.auth_header()?;
            let mut url = format!(
                "{}/{}?pageSize={LIST_PAGE_SIZE}",
                self.base_url,
                encode_path_segment(collection)
            );
            if let Some(ref token) = page_token {
                url.push_str("&pageToken=");
                url.push_str(&encode_query_value(token));
            }
            let (status, text) = send_request(
                "Firestore LIST",
                self.client.get(&url).header("Authorization", &auth),
            )?;
            if status != 200 {
                return Err(map_http_error("Firestore LIST", status, &text));
            }
            let body: Value = serde_json::from_str(&text)
                .map_err(|err| Error::Firestore(format!("invalid JSON from LIST: {err}")))?;

            if let Some(docs) = body.get("documents").and_then(Value::as_array) {
                for doc in docs {
                    results.push(decode_document_json(doc)?);
                }
            }

            match body.get("nextPageToken").and_then(Value::as_str) {
                Some(t) if !t.is_empty() => page_token = Some(t.to_string()),
                _ => break,
            }
        }

        Ok(results)
    }

    fn create_doc(&self, collection: &str, id: &str, fields: &DocFields) -> Result<()> {
        let auth = self.auth_header()?;
        let url = format!(
            "{}/{}?documentId={}",
            self.base_url,
            encode_path_segment(collection),
            encode_query_value(id)
        );
        let payload = json!({ "fields": encode_fields(fields) });
        let (status, text) = send_request(
            "Firestore CREATE",
            self.client
                .post(&url)
                .header("Authorization", &auth)
                .json(&payload),
        )?;
        match status {
            200 => Ok(()),
            409 => Err(Error::AlreadyExists {
                collection: collection.to_string(),
                id: id.to_string(),
            }),
            _ => Err(map_http_error("Firestore CREATE", status, &text)),
        }
    }

    fn update_doc(
        &self,
        collection: &str,
        id: &str,
        fields: &DocFields,
        field_paths: &[String],
    ) -> Result<()> {
        let auth = self.auth_header()?;
        let mut url = format!(
            "{}?currentDocument.exists=true",
            self.doc_url(collection, id)
        );
        for fp in field_paths {
            url.push_str("&updateMask.fieldPaths=");
            url.push_str(&encode_query_value(fp));
        }
        let payload = json!({ "fields": encode_fields(fields) });
        let (status, text) = send_request(
            "Firestore PATCH",
            self.client
                .patch(&url)
                .header("Authorization", &auth)
                .json(&payload),
        )?;
        match status {
            200 => Ok(()),
            404 => Err(Error::NotFound {
                collection: collection.to_string(),
                id: id.to_string(),
            }),
            _ => Err(map_http_error("Firestore PATCH", status, &text)),
        }
    }

    fn delete_doc(&self, collection: &str, id: &str) -> Result<()> {
        let auth = self.auth_header()?;
        let url = self.doc_url(collection, id);
        let (status, text) = send_request(
            "Firestore DELETE",
            self.client.delete(&url).header("Authorization", &auth),
        )?;
        match status {
            200 => Ok(()),
            404 => Err(Error::NotFound {
                collection: collection.to_string(),
                id: id.to_string(),
            }),
            _ => Err(map_http_error("Firestore DELETE", status, &text)),
        }
    }

    fn query_eq(
        &self,
        collection: &str,
        field: &str,
        value: &Value,
        limit: usize,
    ) -> Result<Vec<StoredDoc>> {
        let auth = self.auth_header()?;
        let url = format!("{}:runQuery", self.base_url);
        let payload = json!({
            "structuredQuery": {
                "from": [{ "collectionId": collection }],
                "where": {
                    "fieldFilter": {
                        "field": { "fieldPath": field },
                        "op": "EQUAL",
                        "value": encode_value(value)
                    }
                },
                "limit": limit
            }
        });
        let (status, text) = send_request(
            "Firestore runQuery",
            self.client
                .post(&url)
                .header("Authorization", &auth)
                .json(&payload),
        )?;
        if status != 200 {
            return Err(map_http_error("Firestore runQuery", status, &text));
        }
        let body: Value = serde_json::from_str(&text)
            .map_err(|err| Error::Firestore(format!("invalid JSON from runQuery: {err}")))?;

        let mut results = Vec::new();
        if let Some(rows) = body.as_array() {
            for row in rows {
                if let Some(doc) = row.get("document") {
                    results.push(decode_document_json(doc)?);
                }
            }
        }
        Ok(results)
    }
}

/// Build the HTTP client. Proxy settings are picked up from the standard
/// `HTTPS_PROXY`/`ALL_PROXY` environment variables, and native root
/// certificates honour `SSL_CERT_FILE` (corporate / TLS-inspecting proxies).
/// `ROSARY_CA_BUNDLE` may point at an extra PEM bundle to trust.
/// Certificate verification is never disabled.
fn build_http_client() -> Result<reqwest::blocking::Client> {
    let mut builder = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(HTTP_TIMEOUT_SECS))
        .user_agent(concat!(
            "rosary-plant-house-mcp/",
            env!("CARGO_PKG_VERSION")
        ));

    if let Ok(path) = std::env::var("ROSARY_CA_BUNDLE") {
        let path = path.trim().to_string();
        if !path.is_empty() {
            let pem = std::fs::read(&path)
                .map_err(|err| Error::Config(format!("failed to read CA bundle {path}: {err}")))?;
            let certs = reqwest::Certificate::from_pem_bundle(&pem)
                .map_err(|err| Error::Config(format!("failed to parse CA bundle {path}: {err}")))?;
            if certs.is_empty() {
                return Err(Error::Config(format!(
                    "CA bundle {path} contained no usable certificates"
                )));
            }
            for cert in certs {
                builder = builder.add_root_certificate(cert);
            }
        }
    }

    builder
        .build()
        .map_err(|err| Error::Config(format!("failed to build HTTP client: {err}")))
}

/// Send a request, returning `(status, body_text)`. Transport failures are
/// mapped to clean errors that never contain credentials or headers.
fn send_request(op: &str, request: reqwest::blocking::RequestBuilder) -> Result<(u16, String)> {
    let resp = request.send().map_err(|err| {
        let msg = format!("{op} transport error: {}", err.without_url());
        if op.contains("OAuth2") {
            Error::Auth(msg)
        } else {
            Error::Firestore(msg)
        }
    })?;
    let status = resp.status().as_u16();
    let text = resp.text().unwrap_or_default();
    Ok((status, text))
}

fn map_http_error(op: &str, code: u16, body: &str) -> Error {
    let detail = extract_google_error_message(body);
    if op.contains("OAuth2") {
        Error::Auth(format!("{op} failed with HTTP {code}: {detail}"))
    } else {
        Error::Firestore(format!("{op} failed with HTTP {code}: {detail}"))
    }
}

fn extract_google_error_message(body: &str) -> String {
    if let Ok(v) = serde_json::from_str::<Value>(body) {
        if let Some(err) = v.get("error") {
            let status = err.get("status").and_then(Value::as_str).unwrap_or("");
            let msg = err.get("message").and_then(Value::as_str).unwrap_or("");
            if !status.is_empty() && !msg.is_empty() {
                return format!("{status}: {msg}");
            }
            if !msg.is_empty() {
                return msg.to_string();
            }
            if let Some(s) = err.as_str() {
                let desc = v
                    .get("error_description")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                return if desc.is_empty() {
                    s.to_string()
                } else {
                    format!("{s}: {desc}")
                };
            }
        }
    }
    let trimmed = body.trim();
    if trimmed.len() > 240 {
        format!("{}...", &trimmed[..240])
    } else if trimmed.is_empty() {
        "no error details".to_string()
    } else {
        trimmed.to_string()
    }
}

fn percent_encode(input: &str, unreserved_extra: &[u8]) -> String {
    let mut out = String::with_capacity(input.len());
    for &b in input.as_bytes() {
        if b.is_ascii_alphanumeric()
            || matches!(b, b'-' | b'_' | b'.' | b'~')
            || unreserved_extra.contains(&b)
        {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn encode_path_segment(s: &str) -> String {
    percent_encode(s, &[])
}

fn encode_query_value(s: &str) -> String {
    percent_encode(s, &[])
}

// ---------------------------------------------------------------------------
// In-memory FakeBackend (for tests and local demos)
// ---------------------------------------------------------------------------

#[derive(Default)]
struct FakeState {
    collections: BTreeMap<String, BTreeMap<String, DocFields>>,
    reads: usize,
    writes: usize,
}

/// Thread-safe in-memory [`FirestoreBackend`] implementation for unit and integration tests.
#[derive(Clone)]
pub struct FakeBackend {
    project_id: String,
    state: Arc<Mutex<FakeState>>,
}

impl FakeBackend {
    /// Create an empty in-memory backend for the given fake project ID.
    pub fn new(project_id: impl Into<String>) -> Self {
        Self {
            project_id: project_id.into(),
            state: Arc::new(Mutex::new(FakeState::default())),
        }
    }

    /// Seed a document directly into the in-memory store (bypasses counters).
    pub fn seed(&self, collection: &str, id: &str, fields: DocFields) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.collections
            .entry(collection.to_string())
            .or_default()
            .insert(id.to_string(), fields);
    }

    /// Seed a document from a JSON object value.
    pub fn seed_json(&self, collection: &str, id: &str, doc: Value) {
        if let Value::Object(map) = doc {
            self.seed(collection, id, map);
        } else {
            panic!("seed_json expects a JSON object");
        }
    }

    /// Read a raw stored document without incrementing read counters.
    pub fn snapshot_doc(&self, collection: &str, id: &str) -> Option<DocFields> {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.collections
            .get(collection)
            .and_then(|c| c.get(id))
            .cloned()
    }

    /// Return `(reads, writes)` observed by this backend.
    pub fn counts(&self) -> (usize, usize) {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        (st.reads, st.writes)
    }
}

impl FirestoreBackend for FakeBackend {
    fn project_id(&self) -> &str {
        &self.project_id
    }

    fn get_doc(&self, collection: &str, id: &str) -> Result<Option<DocFields>> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.reads += 1;
        Ok(st
            .collections
            .get(collection)
            .and_then(|c| c.get(id))
            .cloned())
    }

    fn list_collection(&self, collection: &str) -> Result<Vec<StoredDoc>> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.reads += 1;
        let docs = st
            .collections
            .get(collection)
            .map(|c| {
                c.iter()
                    .map(|(id, fields)| StoredDoc {
                        id: id.clone(),
                        fields: fields.clone(),
                    })
                    .collect()
            })
            .unwrap_or_default();
        Ok(docs)
    }

    fn create_doc(&self, collection: &str, id: &str, fields: &DocFields) -> Result<()> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.writes += 1;
        let col = st.collections.entry(collection.to_string()).or_default();
        if col.contains_key(id) {
            return Err(Error::AlreadyExists {
                collection: collection.to_string(),
                id: id.to_string(),
            });
        }
        col.insert(id.to_string(), fields.clone());
        Ok(())
    }

    fn update_doc(
        &self,
        collection: &str,
        id: &str,
        fields: &DocFields,
        field_paths: &[String],
    ) -> Result<()> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.writes += 1;
        let doc = st
            .collections
            .get_mut(collection)
            .and_then(|c| c.get_mut(id))
            .ok_or_else(|| Error::NotFound {
                collection: collection.to_string(),
                id: id.to_string(),
            })?;
        for fp in field_paths {
            if let Some((parent, child)) = fp.split_once('.') {
                let new_val = fields
                    .get(parent)
                    .and_then(Value::as_object)
                    .and_then(|m| m.get(child))
                    .cloned();
                let target_map = doc
                    .entry(parent.to_string())
                    .or_insert_with(|| Value::Object(Map::new()));
                if let Some(map) = target_map.as_object_mut() {
                    match new_val {
                        Some(v) => {
                            map.insert(child.to_string(), v);
                        }
                        None => {
                            map.remove(child);
                        }
                    }
                }
            } else {
                match fields.get(fp) {
                    Some(v) => {
                        doc.insert(fp.clone(), v.clone());
                    }
                    None => {
                        doc.remove(fp);
                    }
                }
            }
        }
        Ok(())
    }

    fn delete_doc(&self, collection: &str, id: &str) -> Result<()> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.writes += 1;
        let col = st
            .collections
            .get_mut(collection)
            .ok_or_else(|| Error::NotFound {
                collection: collection.to_string(),
                id: id.to_string(),
            })?;
        if col.remove(id).is_none() {
            return Err(Error::NotFound {
                collection: collection.to_string(),
                id: id.to_string(),
            });
        }
        Ok(())
    }

    fn query_eq(
        &self,
        collection: &str,
        field: &str,
        value: &Value,
        limit: usize,
    ) -> Result<Vec<StoredDoc>> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.reads += 1;
        let mut out = Vec::new();
        if let Some(col) = st.collections.get(collection) {
            for (id, fields) in col {
                if fields.get(field) == Some(value) {
                    out.push(StoredDoc {
                        id: id.clone(),
                        fields: fields.clone(),
                    });
                    if out.len() >= limit {
                        break;
                    }
                }
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn value_codec_round_trips_all_types() {
        let sample = json!({
            "nullField": null,
            "boolField": true,
            "intField": 42,
            "negInt": -7,
            "doubleField": 3.25,
            "stringField": "Rosary Plant",
            "arrayField": [1, "two", false, null],
            "mapField": { "nested": 99, "label": "ok" },
            "bytesField": { "$firestoreType": "bytes", "value": "AQID" },
            "refField": { "$firestoreType": "reference", "value": "projects/demo/databases/(default)/documents/products/1" },
            "geoField": { "$firestoreType": "geoPoint", "latitude": 10.5, "longitude": 76.2 },
            "nanField": { "$firestoreType": "double", "value": "NaN" },
            "infField": { "$firestoreType": "double", "value": "Infinity" },
            "negInfField": { "$firestoreType": "double", "value": "-Infinity" }
        });

        let encoded = encode_fields(sample.as_object().unwrap());
        assert_eq!(encoded["intField"], json!({ "integerValue": "42" }));
        assert_eq!(encoded["doubleField"], json!({ "doubleValue": 3.25 }));
        assert_eq!(encoded["nanField"], json!({ "doubleValue": "NaN" }));
        assert_eq!(encoded["infField"], json!({ "doubleValue": "Infinity" }));
        assert_eq!(
            encoded["negInfField"],
            json!({ "doubleValue": "-Infinity" })
        );
        assert_eq!(encoded["bytesField"], json!({ "bytesValue": "AQID" }));

        let decoded = Value::Object(decode_fields(&encoded).unwrap());
        assert_eq!(decoded, sample);
    }

    #[test]
    fn timestamp_decodes_to_rfc3339_string() {
        let raw = json!({ "timestampValue": "2027-01-01T12:00:00Z" });
        let decoded = decode_value(&raw).unwrap();
        assert_eq!(decoded, json!("2027-01-01T12:00:00Z"));
    }

    #[test]
    fn google_error_message_extracts_status_and_message() {
        let body = r#"{"error":{"code":403,"message":"Missing permissions","status":"PERMISSION_DENIED"}}"#;
        assert_eq!(
            extract_google_error_message(body),
            "PERMISSION_DENIED: Missing permissions"
        );
    }

    #[test]
    fn fake_backend_supports_dotted_update_mask() {
        let fb = FakeBackend::new("fake-proj");
        fb.seed_json(
            "orders",
            "o1",
            json!({ "customer": { "name": "A", "phone": "111" }, "status": "pending" }),
        );
        let mut patch = DocFields::new();
        patch.insert("customer".into(), json!({ "phone": "222" }));
        fb.update_doc("orders", "o1", &patch, &["customer.phone".into()])
            .unwrap();
        let after = fb.snapshot_doc("orders", "o1").unwrap();
        assert_eq!(after["customer"]["name"], "A");
        assert_eq!(after["customer"]["phone"], "222");
        assert_eq!(after["status"], "pending");
    }
}
