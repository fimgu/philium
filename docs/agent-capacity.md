# Agent capacity and workspace isolation

## Current behavior

Standard agent sessions on macOS use a per-profile concurrency limit for `go build`, `go install`, `go test`, and `go vet` found through their Philium-managed PATH. This is cooperative admission control, not a sandbox or a CPU quota. Absolute paths, commands inside containers or remote pods, and long-lived `go run` commands are outside its scope. Change the limit in Settings before starting new agents. Sessions that are already running keep their launch settings. `PHILIUM_GO_SHIM=0` bypasses the shim for an individual command.

Go build path normalization is opt-in. It uses Go's existing cache in Standard sessions rather than granting Strict agents access to another trust boundary's cache. `-trimpath` can change debugger paths and the paths returned by `runtime.Caller`. Test invocations keep their previous defaults unless explicitly opted in with `PHILIUM_GO_TRIMPATH_TESTS=1`.

The remote Kubernetes execution target and managed task sandboxes were removed (issue #5).
