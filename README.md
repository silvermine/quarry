# Quarry

A serverless hybrid search engine that keeps its index as immutable blocks in object
storage.

Quarry is in early development. The [documentation](docs/README.md) specifies the engine;
the Rust workspace in `crates/` implements it. What the documents specify but the code
does not do yet is marked **Planned, not built:** and listed in the
[overview](docs/overview.md#planned-not-built).

## Developing

```bash
cargo build --workspace
cargo test --workspace
npm ci && npm run standards   # documentation and commit-message standards
```

## License

This software is released under the MIT license. See [the license file](LICENSE) for
more details.
