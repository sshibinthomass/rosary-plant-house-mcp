/**
 * TypeScript declarations for the Rosary Plant House MCP 2.0 code-mode sandbox.
 *
 * Inside `execute`, global `rosary` and `console` are injected.
 * Inside `search`, global `spec` and `console` are injected.
 * Bindings are synchronous; `await` works seamlessly on every call.
 * No filesystem, network, env, process, or timer globals exist in the sandbox.
 */

export interface OpSpec {
  name: string;
  signature: string;
  description: string;
  write: boolean;
  params: string;
  returns: string;
  example: string;
}

export type StockState = "available" | "low" | "out";
export type OrderStatus =
  | "pending"
  | "confirmed"
  | "shipped"
  | "delivered"
  | "cancelled";

export type QtyAvailable = number | "Available" | "Low" | "NA";

export interface ProductSummary {
  id: string;
  title?: string;
  commonName?: string;
  category?: string;
  price?: number;
  salesPrice?: number;
  qtyAvailable?: QtyAvailable;
  inStock?: boolean;
  available?: boolean;
  size?: string;
}

export interface Product extends ProductSummary {
  commonName?: string;
  originalPrice?: number;
  description?: string;
  sunlight?: string;
  watering?: string;
  transit?: string;
  demand?: string;
  placeAvailable?: string;
  indoor?: boolean;
  hanging?: boolean;
  mother?: boolean;
  combo?: boolean;
  isRestocked?: boolean;
  imageUrl?: string;
  imageUrls?: string[];
  /** Internal worker name — only present when includeInternalName: true. */
  name?: string;
  createdAt?: string;
  updatedAt?: string;
  [key: string]: unknown;
}

export interface ProductsOptions {
  search?: string;
  category?: string;
  inStock?: boolean;
  available?: boolean;
  limit?: number;
  offset?: number;
  includeInternalName?: boolean;
  /** Pass ["*"] for all fields (still excluding internal `name` unless includeInternalName: true). */
  fields?: string[];
}

export interface StockSummary {
  id: string;
  title: string | null;
  qtyAvailable: QtyAvailable | null;
  inStock: boolean;
  available: boolean;
  sellable: boolean;
}

export interface SetStockInput {
  state?: StockState;
  quantity?: number;
  available?: boolean;
}

export interface ProductPatch {
  title?: string;
  commonName?: string;
  category?: string;
  price?: number;
  salesPrice?: number;
  originalPrice?: number;
  description?: string;
  size?: string;
  sunlight?: string;
  watering?: string;
  transit?: string;
  demand?: string;
  placeAvailable?: string;
  indoor?: boolean;
  hanging?: boolean;
  mother?: boolean;
  combo?: boolean;
  isRestocked?: boolean;
  imageUrl?: string;
  imageUrls?: string[];
  available?: boolean;
}

export interface CreateProductInput extends ProductPatch {
  title: string;
  internalName?: string;
  state?: StockState;
  qtyAvailable?: QtyAvailable;
  inStock?: boolean;
}

export interface OrderItemInput {
  /** Numeric or string product ID. Never pass `price` (read server-side). */
  productId: string | number;
  quantity: number;
}

export interface OrderItem {
  productId: string;
  name: string;
  price: number;
  quantity: number;
  imageUrl: string;
}

export interface CustomerInput {
  userId?: string;
  name: string;
  phone?: string;
  whatsapp?: string;
  address?: string;
  pincode?: string;
  district?: string;
  state?: string;
}

export interface MaskedCustomer {
  name?: string;
  phone?: string;
  whatsapp?: string;
  district?: string;
  state?: string;
}

export interface Order {
  id: string;
  orderId: string;
  orderUrl?: string;
  items: OrderItem[];
  totalItems: number;
  originalAmount?: number;
  discountAmount?: number;
  discountType?: string;
  discountValue?: number;
  promoCode?: string;
  deliveryCharge?: number;
  manualDiscount?: number;
  totalAmount: number;
  customer: MaskedCustomer | CustomerInput;
  status: OrderStatus;
  archived?: boolean;
  adminNote?: string;
  createdAt?: string;
  updatedAt?: string;
}

export interface OrdersOptions {
  status?: OrderStatus;
  limit?: number;
  offset?: number;
  sinceDays?: number;
  includeCustomer?: boolean;
  archived?: boolean;
}

export interface CreateOrderInput {
  items: OrderItemInput[];
  customer: CustomerInput;
  deliveryCharge?: number;
  manualDiscount?: number;
  promoCode?: string;
  discountAmount?: number;
  decrementStock?: boolean;
  status?: OrderStatus;
  allowUnsellable?: boolean;
}

export interface UpdateOrderPatch {
  deliveryCharge?: number;
  manualDiscount?: number;
  archived?: boolean;
  customer?: Partial<CustomerInput>;
  adminNote?: string;
  note?: string;
}

export interface StatsResult {
  products: {
    total: number;
    inStock: number;
    outOfStock: number;
    hidden: number;
    lowStock: number;
  };
  orders: {
    total: number;
    byStatus: Record<string, number>;
    pendingRevenue: number;
  };
  limited: {
    total: number;
    available: number;
  };
  writesEnabled: boolean;
  projectId: string;
}

export interface DryRunResult<T = Record<string, unknown>> {
  dryRun: true;
  wouldChange: T;
}

export interface RosaryApi {
  stats(): StatsResult;
  products(opts?: ProductsOptions): Array<ProductSummary | Partial<Product>>;
  product(id: string | number, opts?: { includeInternalName?: boolean }): Product | null;
  checkStock(idOrSearch: string | number): StockSummary | StockSummary[];
  orders(opts?: OrdersOptions): Order[];
  order(id: string, opts?: { includeCustomer?: boolean }): Order | null;
  limited(opts?: { available?: boolean; search?: string; limit?: number; offset?: number }): Array<Record<string, unknown>>;
  settings(): Record<string, unknown> | null;
  promoCodes(): Array<Record<string, unknown>>;
  checkoutAttempts(opts?: { limit?: number; offset?: number }): Array<Record<string, unknown>>;

  setStock(id: string | number, input: SetStockInput): StockSummary | DryRunResult;
  updateProduct(id: string | number, patch: ProductPatch): Record<string, unknown> | DryRunResult;
  createProduct(data: CreateProductInput): Record<string, unknown> | DryRunResult;
  deleteProduct(id: string | number, opts: { confirm: true }): Record<string, unknown> | DryRunResult;
  createOrder(input: CreateOrderInput): Record<string, unknown> | DryRunResult;
  updateOrderStatus(id: string, status: OrderStatus): Record<string, unknown> | DryRunResult;
  updateOrder(id: string, patch: UpdateOrderPatch): Record<string, unknown> | DryRunResult;
  updateOrderItems(id: string, items: OrderItemInput[]): Record<string, unknown> | DryRunResult;
  archiveOrder(id: string): Record<string, unknown> | DryRunResult;
  updateLimited(id: string, patch: Record<string, unknown>): Record<string, unknown> | DryRunResult;
  updateSettings(patch: { popup?: Record<string, unknown>; promoCodesEnabled?: boolean; showPlantDescription?: boolean }): Record<string, unknown> | DryRunResult;
  upsertPromoCode(code: string, data: Record<string, unknown>): Record<string, unknown> | DryRunResult;
  deletePromoCode(code: string, opts: { confirm: true }): Record<string, unknown> | DryRunResult;
}

declare global {
  /** Available inside `execute`. */
  const rosary: RosaryApi;
  /** Available inside `search`. */
  const spec: readonly OpSpec[];
  /** Capped console logger available in both tools. */
  const console: {
    log(...args: unknown[]): void;
    info(...args: unknown[]): void;
    warn(...args: unknown[]): void;
    error(...args: unknown[]): void;
  };
}
