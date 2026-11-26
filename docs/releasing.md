# Releasing

A release of Quarry is one version number, one Git tag, and two packages:

| Package | Registry | Made from |
| --- | --- | --- |
| `silvermine-quarry` | [crates.io][crate] | The engine, `crates/quarry` |
| `@silvermine/quarry` | [npm][package] | The Node.js binding, `crates/quarry-node`, with its binaries |

The other crates of the workspace are not published. The npm package contains the Lambda
hosts, so a deployment does not need a crate for them.

**A release cannot be undone.** crates.io lets you yank a version but never delete it or
use its number again, and npm lets you remove a version only for a short time. Do the
checks before you publish.

## Before the first release from a machine

   * **crates.io.** Sign in at crates.io with GitHub, and verify your email address. Make
     an API token with the scopes `publish-new` and `publish-update`, and give it to
     `cargo login`.
   * **npm.** Run `npm login`. Your account must be able to publish in the `silvermine`
     organization: `npm org ls silvermine` shows its members.
   * **Build tools.** The [Node.js binding][binding] tells what `npm run build -- --linux`
     needs.

## Release a version

   1. **Set the version.** Give the same number to `version` in `[workspace.package]` of
      `Cargo.toml` and to `version` in `crates/quarry-node/package.json`. Run
      `cargo update --workspace`, so that `Cargo.lock` has the number. Commit the three
      files, and push the commit to `master`.
   2. **Start from a clean checkout of that commit.** `git status` must show no change.
   3. **Check the crate.** This packs the crate and builds it from the packed files only:

      ```bash
      cargo publish --dry-run -p silvermine-quarry
      ```

   4. **Build and check the npm package.** Read the list of files that `npm pack` prints:
      it must contain two `.node` files and `lambda/bootstrap`.

      ```bash
      cd crates/quarry-node
      npm run build -- --linux
      npm test
      npm pack --dry-run
      ```

   5. **Publish the crate.**

      ```bash
      cargo publish -p silvermine-quarry
      ```

   6. **Publish the npm package.** npm asks for your one-time password.

      ```bash
      cd crates/quarry-node
      npm publish
      ```

   7. **Tag the commit.** The tag is `v` and the version:

      ```bash
      git tag v0.1.0
      git push origin v0.1.0
      ```

[crate]: https://crates.io/crates/silvermine-quarry
[package]: https://www.npmjs.com/package/@silvermine/quarry
[binding]: ../crates/quarry-node/README.md
