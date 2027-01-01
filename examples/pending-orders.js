// Compact summary of non-archived pending orders (customer PII stays masked).
const pending = await rosary.orders({ status: "pending", archived: false, limit: 50 });
const totalRevenue = pending.reduce((sum, o) => sum + (Number(o.totalAmount) || 0), 0);
return {
  count: pending.length,
  totalRevenue: Math.round(totalRevenue * 100) / 100,
  orders: pending.map((o) => ({
    orderId: o.orderId,
    customer: o.customer?.name,
    phone: o.customer?.phone,
    items: o.totalItems,
    totalAmount: o.totalAmount,
  })),
};
