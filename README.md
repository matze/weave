# Weave

Weave is a self-hosted, single-user, web-based frontend to view and edit
[zk](https://github.com/zk-org/zk) notes. It is lightweight, quick and
opinionated. It features

- a single binary with a built-in zk re-implementation (no `zk` binary needed)
- fuzzy search across all note titles, tags, and bodies
- cross-linking and note editing
- syntax highlighting of code blocks
- real-time file watching (external edits show up immediately)
- light and dark mode support
- focus mode

<p align="center"><strong><a href="https://weave.bloerg.net/note/weave">DEMO</a></strong></p>

## Building from source

You need a Rust toolchain (1.100+).

```bash
git clone https://github.com/matze/weave.git
cd weave
cargo build --release
```

The binary ends up in `target/release/weave`.

Run the test suite with:

```bash
cargo test
```

## Quickstart

Point Weave at a zk notebook directory (here we use the demo notebook), set a
password and run the application from source with:

```bash
ZK_NOTEBOOK_DIR="$(pwd)/notebook" WEAVE_ATTACHMENTS="media" WEAVE_PASSWORD="secret" cargo run --release
```

This starts the server on [http://localhost:8000](http://localhost:8000). A demo
instance can be accessed at <https://weave.bloerg.net>. The demo notebook keeps
its images and other static files in `notebook/media`, so `WEAVE_ATTACHMENTS`
points at that subdirectory.

To work on your notes locally without signing in, leave `WEAVE_PASSWORD` unset.
Login is then disabled, every note is readable and editable, and the sign-in
button is hidden. Only do this on a machine you trust, since anyone who can
reach the port can edit your notes.

```bash
ZK_NOTEBOOK_DIR="$(pwd)/notebook" WEAVE_ATTACHMENTS="media" cargo run --release
```

## MCP interface

Weave can expose the notebook over the
[Model Context Protocol](https://modelcontextprotocol.io/) at `/mcp`. The
endpoint is disabled unless `WEAVE_MCP_TOKEN` is set to a non-empty secret:

```bash
WEAVE_MCP_TOKEN="$(openssl rand -hex 32)" \
ZK_NOTEBOOK_DIR="$(pwd)/notebook" WEAVE_ATTACHMENTS="media" \
cargo run --release
```

Every MCP request must send `Authorization: Bearer <token>`. The token grants
full read and write access to the notebook, so treat it like the owner
password. Use a high-entropy value, keep it out of logs, and terminate TLS in
front of Weave before exposing the endpoint beyond loopback.

The server provides `search_notes`, `list_notes`, `get_note`, `list_tags`,
`get_links`, `create_note`, and `update_note` tools. A typical client entry
looks like:

```json
{
  "mcpServers": {
    "weave": {
      "type": "http",
      "url": "https://weave.example.com/mcp",
      "headers": { "Authorization": "Bearer <token>" }
    }
  }
}
```

The Streamable HTTP transport validates the `Host` header against loopback by
default. When Weave is reached through another hostname or address, list it in
`WEAVE_MCP_ALLOWED_HOSTS` (comma-separated, e.g.
`weave.example.com,192.168.1.5:8000`). A missing host entry returns a 403 even
with a valid token.

## Run as a container

Pre-built images for `x86_64` and `aarch64` are published to
`quxfoo/weave:<VERSION>` and `quxfoo/weave:latest`. The final image is based on
[scratch](https://hub.docker.com/_/scratch) and holds the statically linked
`weave` binary. The notebook must be mounted from the host.

Mount the notebook at `/notebook`, which is the image's default
`ZK_NOTEBOOK_DIR`, and make sure user `10001` can write to it.

```bash
docker run \
    -p 8000:8000 \
    -e WEAVE_PASSWORD=secret \
    -e WEAVE_ATTACHMENTS=media \
    -v /path/to/notebook:/notebook \
    quxfoo/weave:latest
```

### Build a container image

The `Dockerfile` is designed to be run on an `x86_64` host but capable of
building images for both `x86_64` and `aarch64` via the `--target` flag:

```bash
docker build -t weave -f Dockerfile --target amd64 .
docker build -t weave -f Dockerfile --target arm64 .
```

`build-docker-image.sh` builds, tags and pushes both architectures together
with a multi-arch manifest. A clean checkout of a tagged commit is published as
that tag and moves `latest`; any other revision, including commits after a tag,
is published as `<nearest tag>-<commit>[-dirty]` and leaves `latest` alone.

## Environment variables

| Variable | Description | Default |
|---|---|---|
| `ZK_NOTEBOOK_DIR` | Path to the zk notebook directory | (required) |
| `WEAVE_PASSWORD` | Password for signing in; unset disables login and opens all notes | (empty, login disabled) |
| `WEAVE_PORT` | Port the server listens on | `8000` |
| `WEAVE_HOST` | IP address the server listens on | `127.0.0.1` |
| `WEAVE_ATTACHMENTS` | Subdirectory inside `ZK_NOTEBOOK_DIR` serving static files under the same URL path (e.g. `media`) | (disabled) |
| `WEAVE_MCP_TOKEN` | Bearer token for the MCP endpoint at `/mcp`; unset or empty disables MCP | (empty, MCP disabled) |
| `WEAVE_MCP_ALLOWED_HOSTS` | Extra comma-separated `Host` values accepted by the MCP transport beyond loopback | (loopback only) |

## License

MIT
