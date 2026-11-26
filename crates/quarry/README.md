# silvermine-quarry

Quarry is a serverless hybrid search engine that keeps its index as immutable blocks in
object storage. This crate is the engine: the producer API, the builder, garbage
collection, and the query path.

```bash
cargo add silvermine-quarry
```

The library has the name `quarry`:

```rust
use quarry::engine::Engine;
```

The [repository][repository] tells what Quarry is and whether it is ready for your data,
and its [documentation][documentation] specifies the engine. To use Quarry from Node.js,
see the npm package [`@silvermine/quarry`][binding].

## License

This software is released under the MIT license.

[repository]: https://github.com/silvermine/quarry#readme
[documentation]: https://github.com/silvermine/quarry/blob/master/docs/README.md
[binding]: https://www.npmjs.com/package/@silvermine/quarry
