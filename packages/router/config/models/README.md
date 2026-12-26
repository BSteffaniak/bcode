# brouter_config_models

Serde-compatible configuration models for brouter.

`BrouterConfig` is the top-level type. Deserializing it directly does not apply provider presets or
validate the result; to load a configuration file, use `load_config` from
[`brouter_config`](../README.md). The settings are described in the
[configuration schema](../../docs/config.md).
