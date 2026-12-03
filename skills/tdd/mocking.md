# When to Mock

Mock at **system boundaries** only:

- External APIs (payment, email, etc.)
- Databases (sometimes — prefer a test DB)
- Time and randomness
- The file system (sometimes)

Don't mock:

- Your own classes and modules
- Internal collaborators
- Anything you control

## Designing for Mockability

At a system boundary, shape the interface so a mock is easy
to stand up:

**1. Use dependency injection**

Hand external dependencies in as arguments instead of
constructing them on the inside:

```typescript
// Easy to mock
function processPayment(order, paymentClient) {
  return paymentClient.charge(order.total);
}

// Hard to mock
function processPayment(order) {
  const client = new StripeClient(process.env.STRIPE_KEY);
  return client.charge(order.total);
}
```

**2. Prefer SDK-style interfaces over generic fetchers**

Give each external operation its own specific function
rather than funnelling everything through one generic
function with conditional logic:

```typescript
// GOOD: Each function is independently mockable
const api = {
  getUser: (id) => fetch(`/users/${id}`),
  getOrders: (userId) => fetch(`/users/${userId}/orders`),
  createOrder: (data) => fetch('/orders', { method: 'POST', body: data }),
};

// BAD: Mocking requires conditional logic inside the mock
const api = {
  fetch: (endpoint, options) => fetch(endpoint, options),
};
```

The SDK style buys you:

- Each mock returns one specific shape
- No conditional logic in test setup
- A clear view of which endpoints a test exercises
- Type safety per endpoint
