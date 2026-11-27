# Agent capacity and workspace isolation

## Current behavior

Standard agent sessions on macOS use a per-profile concurrency limit for `go build`, `go install`, `go test`, and `go vet` found through their Philium-managed PATH. This is cooperative admission control, not a sandbox or a CPU quota. Absolute paths, commands inside containers or remote pods, and long-lived `go run` commands are outside its scope. Change the limit in Settings before starting new agents. Sessions that are already running keep their launch settings. `PHILIUM_GO_SHIM=0` bypasses the shim for an individual command.

Go build path normalization is opt-in. It uses Go's existing cache in Standard sessions rather than granting Strict agents access to another trust boundary's cache. `-trimpath` can change debugger paths and the paths returned by `runtime.Caller`. Test invocations keep their previous defaults unless explicitly opted in with `PHILIUM_GO_TRIMPATH_TESTS=1`.

## Proposed Kubernetes rollout

| Mode | Use it for | Compatibility |
| --- | --- | --- |
| Dedicated kind cluster | Cluster-wide add-ons, Kubernetes upgrades, control-plane experiments | Keep current create/list/delete commands, kubeconfigs, and port mappings. Do not move or adopt existing clusters. |
| Namespace on a shared local cluster | Ordinary workloads with namespaced resources | Opt in for newly created environments only. Use scoped credentials, resource quotas and limits, and verified network isolation. |
| Namespace on an EKS or other configured cluster | The same namespaced workloads on remote capacity | Opt in by an explicit cluster/context selection. Keep the existing remote-pod workflow and namespace unchanged by default. |

A namespace is not a virtual Kubernetes control plane. Workloads that need CRDs or other cluster-scoped resources, or a stronger boundary between mutually untrusted tenants, must use a dedicated cluster or a separately validated virtual-cluster mode. Never give agents the provisioner's kubeconfig. Do not report isolation active until the selected cluster has verified policies that enforce it.

`k8s_exec.namespace_manifest` and `k8s_exec.workspace_pod_manifest` only render a candidate policy bundle and matching Linux pod. They do not provision a namespace, bind permissions, launch pods, or delete resources. The image must support running as UID and GID 1000. The template allows traffic only between pods in that namespace, so DNS and external access would need explicit policy before use. Legacy runner behavior is unchanged.

Before enabling shared mode, verify quota enforcement, lateral traffic denial, scoped service-account permissions, and two-agent cleanup on both a disposable local cluster and an explicitly authorized EKS sandbox. Persist the creation target and the resource identity for cleanup. Treat a changed target, missing ownership record, or mismatched identity as a refusal to delete, not a fallback to the current context. No existing environment is stopped or migrated by turning the new mode on or off.

`k8s_exec.workspace_target` is a read-only preflight. It requires Remote Execution to be enabled and an explicit kubeconfig and context. It reads the selected cluster's `kube-system` namespace UID as an identity marker. It does not prove that network policy, RBAC, or quota enforcement is available.

`k8s_exec.workspace_namespace_dry_run` compares that UID to the caller's expected target and submits the Namespace object for server-side admission without persisting it. It requires permission to create namespaces. A pass covers admission of this object only, not quota, RBAC, pod admission, or network enforcement.
