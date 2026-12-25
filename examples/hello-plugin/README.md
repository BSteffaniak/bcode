# Hello plugin example

The hello crate implements BMUX's author trait (`impl Plugin`) and serves its
own contract, `example-hello/v1`, from the providers generated out of
[`bpdl/hello.bpdl`](bpdl/hello.bpdl). It also serves one tool (`tool/v2`), a
visual adapter (`tui-visual-adapter/v1`), an authentication provider and two
event subscriptions, so it shows every kind of thing a plugin declares.

`bcode_plugin_sdk::declared_plugin!` turns the type and its `bcode-plugin.toml`
into the crate's `plugin_definition()`. Bundled hosts register that definition
directly. The same crate packages itself as a dynamic library through BMUX's
packager: the macro emits the entry symbol only in packaged builds, and the crate
declares the `dynamic-backend`/`dynamic-frontend` role features. No wrapper crate
is involved.

```sh
python3 scripts/package-plugin.py \
  --implementation-manifest examples/hello-plugin/Cargo.toml \
  --component backend --build
```

Call an operation with the JSON object of its parameters:

```sh
bcode plugin invoke example.hello example-hello/v1 echo '{"message": "hello"}'
```

See [Dynamic plugin packaging](../../docs/dynamic-plugin-packaging.md) for:

- component features;
- installation (`scripts/install-bundled-plugins.sh`, `--install-root`);
- the test fixtures that package this crate for dynamic coverage.

Native loading is trusted, not a sandbox. Installation publishes immutable
artifacts and never activates them, changes the selected runtime or restarts a
daemon.
