# Browser runtime

The [public viewer](../README.md) uses the HTML and worker templates here. The release packager supplies the trusted origin and checks executable dependencies. Editing these templates changes the release inputs.

## Follow a request

1. [index.html](index.html) starts the browser interface. [The interface](../src/interface.rs) selects a network and connects to the shared runtime.
2. [worker.js](worker.js) hosts the Swarm node. Tabs using the same worker share its peer identity, connections and accounting. A network change clears old peers and invalidates stale connection attempts.
3. [Retrieval](../src/retrieval.rs) selects peers and checks chunks. Peer credit can delay a read. The worker handles network work separately from rendering, but shared CPU and memory still limit concurrent streams.
4. [service.js](service.js) handles browser requests for paths and ranges. A single file can open from a blob URL. A site with relative assets needs routing for those requests.

## App permissions

[The loader](../src/isolated_moderator.rs) matches the Swarm root and role, checks the page and guideline hashes, then opens a sandboxed frame. [The host](../src/moderator_host.js) restricts what the frame can request. Keep untrusted documents outside the trusted viewer origin.

The node's peer identity lasts for the worker session. Persistent storage can outlive the tab. Protect stored signing material and backups when changing origins or browser profiles. The viewer's storage account and an app's wallet authorization are separate.

## Development examples

[Basic client](example.html) · [Streaming](hls-stream-example.html) · [JSON sync](issue-1-json-sync-example.html)

For portable feeds, pass an externally owned wallet address to `postFeedBytes`. Each update requests `personal_sign`. Without that argument the client uses its stored identity. A signature does not supply a private key. See the [library API](../README.npm.md) for usage.
