// Create a sample order using obviously fake data (prices are read from products server-side).
// Run with --dry-run first to inspect totals and stock decrements.
return await rosary.createOrder({
  items: [{ productId: 101, quantity: 2 }],
  customer: {
    name: "Sample Customer",
    phone: "9800000000",
    whatsapp: "9800000000",
    address: "123 Example Street",
    pincode: "600001",
    district: "Sample District",
    state: "Sample State",
  },
  deliveryCharge: 60,
  decrementStock: true,
});
