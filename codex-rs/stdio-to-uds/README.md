# codex-stdio-to-uds

Traditionally, there are two transport mechanisms for an MCP server: stdio and HTTP.

This crate helps enable a third, which is UNIX domain socket, because it has the advantages that:

- The UDS can be attached to long-running process, like an HTTP server.
- On Windows, the server can place its socket in a directory with restricted access.

To that end, this crate provides an adapter between a UDS and stdio. Start an MCP
server that listens on a socket, then configure Codex to launch the adapter with
exactly one argument: the server's socket path. For example, on Windows in
`config.toml`:

```toml
[mcp_servers.example]
command = "codex-stdio-to-uds"
args = ['C:\path\to\mcp.sock']
```

The adapter executable must already be built and available on `PATH`, or `command`
must be its absolute path. Both the adapter and its socket backend in this checkout are Windows-only.

Unfortunately, the Rust standard library does not provide support for UNIX domain sockets on Windows today even though support was added in October 2018 in Windows 10:

https://github.com/rust-lang/rust/issues/56533

As a workaround, this crate uses `codex-uds`, which provides a Windows async UDS API backed by https://crates.io/crates/uds_windows on Windows.

## Completion policy

The adapter is process-scoped and may be run only once. Native stdio workers
are detached from the async runtime, with bounded chunk staging; cancellation
does not wait for a blocked OS read or write. Stdin EOF half-closes socket writes
and continues reading responses. Socket read EOF ends the session after stdout
is physically flushed, even if stdin remains open.

An input failure is retained while responses drain for at most five seconds.
The adapter waits at most five seconds for each stdout write-and-flush receipt;
this does not limit the native operation itself. A timeout or sink failure returns
an error, not flushed success.
