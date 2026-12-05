---
name: testing-strategy
description: Use when writing or reviewing tests in Go or React/TypeScript — covers table-driven tests, testify assertions, interface mocking, RTL query priority, MSW v2 handlers, what not to test, and test environments (reuse the shared stack, label with amp.ticket=<id>, prove teardown).
userInvokable: true
---

# Testing Strategy

## Go — Table-Driven Tests

```go
func TestAdd(t *testing.T) {
    tests := []struct {
        name    string
        a, b    int
        want    int
        wantErr bool
    }{
        {name: "positive numbers", a: 2, b: 3, want: 5},
        {name: "negative result", a: 1, b: -4, want: -3},
        {name: "overflow returns error", a: math.MaxInt, b: 1, wantErr: true},
    }
    for _, tt := range tests {
        t.Run(tt.name, func(t *testing.T) {
            got, err := Add(tt.a, tt.b)
            if tt.wantErr {
                require.Error(t, err)
                return
            }
            require.NoError(t, err)
            assert.Equal(t, tt.want, got)
        })
    }
}
```

| Rule | Do | Don't |
|------|-----|-------|
| Subtests | `t.Run(tt.name, func(t *testing.T) {...})` | Flat `TestFoo_case1` functions |
| Names | `"empty input returns error"` | `"test1"`, `"case2"` |
| Filtering | Subtests allow `go test -run TestFoo/empty` | Can't filter flat tests |

## Go — Assertions

| Use | When | Instead of |
|-----|------|------------|
| `require.NoError(t, err)` | Setup / preconditions — stops on failure | `if err != nil { t.Fatal(err) }` |
| `assert.Equal(t, want, got)` | Actual result checks — continues on failure | `require` for everything |
| `assert.Equal(t, want, got, "msg")` | Always add a message | No message (hard to debug) |

## Go — Mocking

| Rule | Do | Don't |
|------|-----|-------|
| Target | Define minimal interface; mock the interface | Mock concrete structs |
| Integration | Use real DB for integration tests | Mock the DB for integration tests |
| Depth | Test real behavior at boundaries | Mock 5 layers deep for 3 lines of logic |

## React — RTL Query Priority

| Priority | Query | Use for |
|----------|-------|---------|
| 1st | `getByRole` | Interactive elements — buttons, inputs, links |
| 2nd | `getByLabelText` | Form inputs with labels |
| 3rd | `getByText` | Static text content |
| Last | `getByTestId` | Last resort only — fragile implementation detail |

| Rule | Do | Don't |
|------|-----|-------|
| Events | `userEvent.click(el)` | `fireEvent.click(el)` |
| Behavior | Test what the user sees | Test internal state or refs |
| Async | `await findByRole(...)` | `getByRole` without waiting for async state |

## React — MSW v2

```ts
import { http, HttpResponse } from 'msw'

// Global handler
const handlers = [
  http.get('/api/items', () => HttpResponse.json([{ id: '1' }])),
]

// Per-test override
server.use(
  http.get('/api/items', () => HttpResponse.json({ error: 'oops' }, { status: 500 }))
)
```

| Rule | Do | Don't |
|------|-----|-------|
| Imports | `import { http, HttpResponse } from 'msw'` | `import { rest } from 'msw'` (v1 API) |
| Per-test | `server.use(...)` inside the test | Mutate global handlers |
| Reset | `afterEach(() => server.resetHandlers())` | Shared handler state between tests |

## What NOT to Test

| Don't test | Why |
|------------|-----|
| Snapshot tests of complex UI | Brittle — breaks on minor DOM changes, no behavioral signal |
| Internal component state | Implementation detail — test visible behavior instead |
| Mocked integrations end-to-end | Not testing real behavior |
| Framework behavior (React rendering) | Already tested by React itself |
| Third-party library correctness | Not your code |

## Test Environments

Build tickets don't start docker, compose or kube environments. Running the change in an environment
belongs to the dedicated **test ticket**, which owns that environment end to end.

- **Reuse the shared local stack.** If the project has one (its docker compose stack or local kube
  cluster, named in the ticket's `test_env` metadata), test against it. Don't stand up a fresh copy
  per ticket: copies collide on ports, volumes and cluster names and double the machine load. Test
  tickets on the same `test_env` are serialized with `depends_on`, so the env is yours while you run.
- **Label everything you start with `amp.ticket=<your ticket id>`**: containers, volumes, networks,
  pods, namespaces. Docker: `--label amp.ticket=<id>` (compose: `labels:` on each service, volume and
  network). Kube: `kubectl label ns <ns> amp.ticket=<id>` and `metadata.labels` on what you apply.
  The label is what makes cleanup a filter instead of a guess.
- **Tear down everything you started before you complete**: containers, volumes, networks, pods,
  namespaces, port-forwards, background processes. Leave the shared stack itself as you found it.
- **Prove it.** Run these and put the empty output in your completion comment:

```bash
docker ps -a --filter label=amp.ticket=<id>
kubectl get all -l amp.ticket=<id> --all-namespaces
kubectl get ns -l amp.ticket=<id>
```

  Each must list nothing (`kubectl get all` doesn't cover namespaces, so check them too). Skip the
  kubectl lines only when the ticket used no cluster, and say so.
- **Never leave per-ticket clones** (a second compose project, an extra kind cluster, a copied
  namespace) running or on disk. A test ticket that leaves its env running is not done, even if
  every test passed.
