# brouter_introspection

Generic cache and dynamic policy helpers for live provider introspection.

This crate does not contact providers. Fetch snapshots with `ProviderClient::introspect` from
[`brouter_provider`](../provider/README.md); their types are in
[`brouter_introspection_models`](models/README.md).

* `IntrospectionCache` holds one snapshot per provider in its `providers` map. `save` writes it to a
  JSON file and `load` reads it back, failing if the file does not exist. Paths are used as given
  (`~` is not expanded). `fresh_snapshot` returns a provider's snapshot unless it is older than the
  given age in milliseconds.
* `dynamic_policy_effects` turns the account state in snapshots into effects that exclude or penalize
  models, or disable attributes, using the thresholds in `DynamicPolicyConfig`. It only returns the
  effects; to apply them, pass them in the options of `Router::route_chat_with_options` from
  [`brouter_router`](../README.md).

To set the cache path and thresholds for a brouter server, see `[router.metadata]` and
`[router.dynamic_policy]` in the [configuration schema](../docs/config.md).
