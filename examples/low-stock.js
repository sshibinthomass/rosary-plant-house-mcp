// List live plants marked "Low" or with numeric quantity 1..5.
const live = await rosary.products({ available: true, inStock: true });
return live
  .filter((p) => p.qtyAvailable === "Low" || (typeof p.qtyAvailable === "number" && p.qtyAvailable > 0 && p.qtyAvailable <= 5))
  .map((p) => ({ id: p.id, title: p.title, qtyAvailable: p.qtyAvailable }));
