# brouter_config

Configuration loading, validation, and conversion helpers for brouter.

## Usage

```rust
let path = brouter_config::resolve_config_path(None)?;
let config = brouter_config::load_config(&path)?;
let warnings = brouter_config::validate_config_warnings(&config);
let models = brouter_config::routeable_models(&config);
```

`resolve_config_path` returns the first of these that exists:

1. The path passed to it (if that file is missing, the search continues)
2. `$BROUTER_CONFIG`
3. `$XDG_CONFIG_HOME/brouter/brouter.toml`, or `$HOME/.config/brouter/brouter.toml` when `XDG_CONFIG_HOME` is unset
4. `./brouter.toml`

`load_config` applies provider presets, providers auto-detected from environment variables, and
other defaults before validating. It fails on unknown keys and on every mistake that `validate_config`
finds, such as an unknown capability in a selector or a negative budget. `validate_config_warnings`
reports what is allowed but probably not meant, such as a setting without effect.

See the [configuration schema](../docs/config.md) and [example configuration](../brouter.example.toml).
