# Hello plugin example

The hello crate implements BMUX's author trait (`impl Plugin`) and serves its
own contract, `example-hello/v1`, from the providers generated out of
[`bpdl/hello.bpdl`](bpdl/hello.bpdl). It also serves one tool (`tool/v2`), a
visual adapter (`tui-visual-adapter/v1`), an authentication provider, a TUI
frontend (in builds with `tui`) and two event subscriptions. The frontend has
surfaces, commands, a status reporter, a composer contributor (`%he`) and a
durable interaction (`hello-name`).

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

This plugin is not bundled into the `bcode` executable. Package and install its
backend into a plugin root:

```sh
python3 scripts/stage-plugin.py examples/hello-plugin target/hello-plugins
```

Installing a changed build into the same root leaves two backends, which
discovery refuses, so remove the root's `example.hello` directory first.

Enable it in your Bcode configuration:

```toml
[plugins]
enabled = ["example.hello"]
```

Call an operation with the JSON object of its parameters:

```sh
bcode plugin invoke --root target/hello-plugins example.hello example-hello/v1 echo '{"message": "hello"}'
```

Only commands given `--root` read `target/hello-plugins`. For the daemon and the
TUI to load the plugin, install it into one of the
[default plugin roots](../../docs/plugins.md#bundled-and-discovered-plugins).
While it is enabled there, its visual adapter replaces the TUI's cards for shell
commands with a `hello dynamic` line, which hides the command and its output.
The `hello-probe` surface needs the frontend component installed there too.

See [Dynamic plugin packaging](../../docs/dynamic-plugin-packaging.md) for:

- component features;
- the test fixtures that package this crate for dynamic coverage.

Native loading is trusted, not a sandbox. Installation publishes immutable
artifacts and never activates them, changes the selected runtime or restarts a
daemon.
