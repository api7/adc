# third-party-licenses

Writes the `THIRD_PARTY_LICENSES` file that ships with the `adc` binary in the Docker image, the release archives and the npm platform packages. The file is generated in every build and never committed.

```bash
cargo run --locked -p third-party-licenses -- --output THIRD_PARTY_LICENSES [--target <triple>]
```

It lists, for one target:

- every crate `adc-cli` depends on, procedural macros included, as `cargo tree` resolves it. License files, notices and the comments in the source that carry their own copyright line all come from the published crate.
- the Rust standard library and the crates compiled into it, from the notices in the toolchain, and musl and LLVM libunwind for musl targets. The target has to be installed with `rustup target add`.
- code copied into a crate whose own license files do not credit the origin, from `EMBEDDED` in [`src/exceptions.rs`](src/exceptions.rs).

## When the build fails

- **A crate has no license text.** Look for the text in the upstream repository and add it to `MISSING_TEXTS`. Use the standard text of the declared license when upstream has none either, and say so in `source`.
- **An exception is unused or out of date.** `MISSING_TEXTS`, and `MISSING_NOTICES` for upstream `NOTICE` files, hold for one exact version. After an update, check that the new version still has no text and that the upstream text is unchanged, then update the version, or remove the entry.
- **The evidence for an `EMBEDDED` entry is gone.** Check whether the copied code is still in the crate, then update or remove the entry.
- **musl changed.** The Rust toolchain links another musl release. Replace `texts/musl.txt` with its `COPYRIGHT` file and update `MUSL_VERSION`.

`scripts/check-licenses.py` compares the file with the crates whose source paths are in the built binary.
