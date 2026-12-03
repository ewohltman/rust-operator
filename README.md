# `rust-operator`

A Kubernetes operator written in Rust with [kube-rs](https://kube.rs), built one step at a
time as a way of learning both.

The target is a **`Webpage` operator**. You create a `Webpage` resource containing some HTML, or
naming a ConfigMap that holds it, and the operator serves it with nginx at `https://<name>.ephemeral-roles.net/`. It creates a
namespace holding a ConfigMap, a Deployment, a Service, and a Gateway API HTTPRoute, keeps them in
sync with the resource, and reports status back on it.

```yaml
apiVersion: demo.ephemeral-roles.net/v1alpha1
kind: Webpage
metadata:
  name: hello
spec:
  replicas: 2
  html: |
    <!doctype html>
    <html><body><h1>Hello from a custom resource</h1></body></html>
```

## Status

Steps 0–14 of [`LEARN.md`](LEARN.md) are done (see its progress checklist), plus a side step that
packages and deploys an MVP ahead of the roadmap. What exists today:

- **`Webpage` CRD** (`demo.ephemeral-roles.net/v1alpha1`, short name `wp`), defined in
  `src/lib.rs`. The page comes from exactly one of `spec.html` (inline) or
  `spec.htmlFrom.configMapName` (the `index.html` key of a ConfigMap in the `Webpage`'s
  namespace), enforced by a CEL rule. `replicas` defaults to 1 (range 0–10). Inline `html` has a
  1,000,000-character limit and a CEL rule requiring it to start with `<!doctype html>` (any
  case). `kubectl get wp` shows a `Ready` column. The generated manifest is committed as
  `manifests/crd.json`, and a unit test fails if it drifts.
- **Shared library code**: `thiserror` error types, with the controller's errors split into
  permanent and transient ones, a `tracing` setup, the kind-context guard that refuses to talk
  to any cluster whose context doesn't start with `kind-`, and pure `new_*` builders for the
  namespace, the four children, and the status, each with a unit test.
- **Exercises** for steps 2–7 in `examples/`: connecting, listing pods, server-side apply of
  a ConfigMap, the dynamic API, watchers, and reflectors. `crdgen` prints the CRD and
  `wpgen` prints a sample `Webpage`.
- **The controller** in `src/main.rs`, wrapped in a finalizer
  (`demo.ephemeral-roles.net/finalizer`). For each `Webpage` `<name>` in namespace `<ns>`, it:
  - records the `Webpage` as key `<ns>.<name>` in a shared index ConfigMap,
    `default/webpage-index`. Every reconcile writes that one ConfigMap, so it uses a
    read-modify-replace guarded by `resourceVersion` rather than server-side apply, and a
    conflict just retries;
  - rejects inline HTML over 1,000,000 bytes, which the character limit can miss for multi-byte
    text: it sets `Ready=False` with reason `HtmlTooLarge`, emits one Warning Event, and waits
    for the spec to change;
  - binds the URL `https://<name>.ephemeral-roles.net` by creating the namespace `wp-<name>`,
    labeled `demo.ephemeral-roles.net/bound-namespace=<ns>`. Namespace names are unique, so
    only one `Webpage` can create it. A second `Webpage` named `<name>` in another namespace
    gets `Ready=False` with reason `UrlInUse`, naming the `Webpage` that holds the URL, plus one
    Warning Event, and touches nothing. It gets the URL once the holder is deleted. A
    `wp-<name>` namespace without the label is never adopted, so one made before the label
    needs it by hand: `kubectl label ns wp-<name> demo.ephemeral-roles.net/bound-namespace=<ns>`;
  - server-side applies, as field manager `rust-operator`, that namespace's labels: the one
    above, `ephemeral-roles.net/public-gateway=true` (so its routes can attach to the shared
    Gateway) and `linkerd.io/inject=enabled`;
  - for `htmlFrom`, reads the named ConfigMap. If it or its `index.html` key is missing, it sets
    `Ready=False` with reason `ConfigMapNotFound` or `ConfigMapKeyNotFound` and waits for a
    change instead of retrying;
  - then, concurrently and owned by that namespace, a ConfigMap holding the HTML, an nginx
    Deployment that mounts it, a Service on port 80, and an HTTPRoute for
    `<name>.ephemeral-roles.net` attached to the `public` Gateway in `envoy-gateway-system`
    (listener `https-wildcard`);
  - writes `status.readyReplicas`, `status.observedGeneration`, and a `Ready` condition
    (`Unknown`/`Waiting` until the Deployment reports, then `False`/`Progressing` or
    `True`/`Ready`, with the page's URL as its message). The status is deterministic, so an
    idle cluster doesn't hot-loop.

  When a `Webpage` is deleted, the finalizer removes its index entry and, if it holds the URL,
  deletes `wp-<name>`, which takes the children with it. Both steps treat "already gone" as
  success.

  `.owns()` can't map the children back: the namespace is cluster-scoped and everything else is
  owned by it. So the controller watches the namespace and the children (filtered by a
  managed-by label) and maps them by name to every `Webpage` `<name>`: the holder, and any
  waiting for the URL. It also watches all ConfigMaps. A ConfigMap change
  reconciles every `Webpage` in the same namespace whose `htmlFrom` names it, found through the
  controller's own cache, so editing that ConfigMap updates the page without touching the
  `Webpage`. After a successful reconcile it resyncs every 5 minutes; transient errors retry
  after 5 seconds, and permanent ones wait for a change. It uses the in-cluster config or,
  outside a cluster, the kubeconfig's current context. The operator doesn't run the kind guard,
  so check your context before
  `cargo run`.
- **Packaging**: a `Dockerfile` (release build on `rust:1.99.1` with dependencies cached in
  their own layer, distroless runtime image) and manifests for the operator's namespace, a
  least-privilege ClusterRole (`delete` only on namespaces, for the finalizer), and a
  single-replica `Recreate` Deployment that runs as non-root with a read-only root
  filesystem.
- **A demo page**: `static/demo.html` is an interactive diagram of how the operator serves a
  page, and `static/demo.yml` wraps it in a `Webpage` named `demo`.

A CEL rule on the CRD limits `Webpage` names to DNS labels of at most 55 characters, since the
name becomes the URL, the `wp-<name>` namespace and the `webpage-<name>` instance label.

Not done yet: production readiness (steps 15–19): integration tests, metrics, health probes, leader election, and CI for the image.

To try the controller on kind:

```sh
# The HTTPRoute child needs the Gateway API CRDs:
# https://gateway-api.sigs.k8s.io/guides/#installing-gateway-api
kubectl config current-context            # must print kind-*; cargo run doesn't check
make crd                                  # regenerate manifests/crd.json
kubectl apply -f manifests/crd.json
cargo run                                 # the operator
cargo run --example wpgen | kubectl apply -f -
kubectl wait --for=condition=Ready wp/example
kubectl describe webpage example          # status, conditions, and Events
kubectl get configmap,deployment,service,httproute -n wp-example   # its children
kubectl get configmap webpage-index -n default -o jsonpath='{.data}'
```

Nothing routes `*.ephemeral-roles.net` to a kind cluster, but
`kubectl port-forward -n wp-example svc/example 8080:80` shows the page.
`kubectl delete webpage example` then exercises the finalizer, which removes `wp-example` and
the index entry.

To deploy the operator in-cluster:

```sh
make build                                # docker image ewohltman/rust-operator:latest
docker push ewohltman/rust-operator:latest
kubectl apply -f manifests/               # CRD, namespace, RBAC, Deployment
kubectl apply -f static/demo.yml          # serves the demo page at demo.ephemeral-roles.net
```

## Roadmap

| Phase                        | Steps | What it covers                                                                                           |
|------------------------------|-------|----------------------------------------------------------------------------------------------------------|
| 0. Foundations               | 0–1   | Async Rust and Kubernetes basics, a local kind cluster, dependencies                                     |
| 1. Talking to the API server | 2–5   | Connecting, reading typed resources, server-side apply, the dynamic API                                  |
| 2. Watching for changes      | 6–7   | Watchers, reflectors, and cached stores                                                                  |
| 3. Custom resources          | 8     | The `Webpage` CRD, schema defaults, and CEL validation                                                   |
| 4. Building the operator     | 9–14  | The controller, child resources, status and conditions, errors and Events, finalizers, related resources |
| 5. Production readiness      | 15–19 | Testing, observability, packaging and RBAC, tuning, CI and supply chain                                  |

`LEARN.md` also has a **Ground rules** section: the Rust and operator practices every step is
held to, such as typed errors, no `unwrap()` on cluster data, idempotent reconciles, and
server-side apply.

The roadmap was last checked against kube 5.0, k8s-openapi 0.29 (Kubernetes 1.37), and
schemars 1.x.

## Getting started

You need:

- [rustup](https://rustup.rs). The toolchain is pinned in `rust-toolchain.toml` (Rust 1.99.1
  with rustfmt and clippy) and is installed automatically.
- Docker, [kind](https://kind.sigs.k8s.io/), and `kubectl`.

```sh
kind create cluster --name learn      # switches your context to kind-learn
kubectl config current-context        # must print kind-learn
cargo build
```

`make help` lists shortcuts for the common commands. Then start at step 0 of
[`LEARN.md`](LEARN.md). Each exercise is an example you run with
`cargo run --example <name>`, for instance `cargo run --example 03_list_pods`.

> **Use a throwaway cluster.** kube-rs and `kubectl` both act on your kubeconfig's *current
> context*. Check it before running anything that writes, and only ever point this project at
> a local `kind-*` cluster.

## Layout

This is the planned layout. `tests/` doesn't exist yet.

```text
src/
  lib.rs              # Webpage CRD types and shared code (examples import this)
  main.rs             # the operator
examples/
  NN_<name>.rs        # one exercise per LEARN.md step, prefixed with the step number
  crdgen.rs           # prints the CRD manifest
  wpgen.rs            # prints a sample Webpage
tests/
  integration.rs      # cluster-dependent tests, marked #[ignore]
manifests/
  crd.json            # generated by crdgen and committed
  00-namespace.yaml   # the operator's namespace
  01-rbac.yaml        # ServiceAccount, ClusterRole, ClusterRoleBinding
  02-deployment.yaml  # the operator Deployment
static/
  demo.html           # interactive diagram of the operator's flow
  demo.yml            # demo.html wrapped in a Webpage
Dockerfile            # builds the operator image
```

## Development

CI runs three checks on pushes to `main` and on pull requests. Run them before pushing:

```sh
cargo fmt --all -- --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test --all-features
```

`unsafe` code is forbidden and `clippy::pedantic` is enabled, so every pedantic warning fails
CI, in examples and tests too. `make test` runs the tests under `cargo llvm-cov`, which you
install with `cargo install cargo-llvm-cov`.

Tests that need a cluster are marked `#[ignore]`. Once they exist, run them against kind
with `cargo test -- --ignored`.

## License

[MIT](LICENSE)
