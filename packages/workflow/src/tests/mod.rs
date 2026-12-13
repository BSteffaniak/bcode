//! Engine tests. Behavioral tests run against both storage backends.

/// Generate a memory and an `SQLite` test for each listed `async fn(Backend)`.
macro_rules! both_backends {
    ($($name:ident),* $(,)?) => {
        $(
            mod $name {
                #[tokio::test]
                async fn memory() {
                    super::$name($crate::tests::support::Backend::Memory).await;
                }

                #[tokio::test]
                async fn sqlite() {
                    super::$name($crate::tests::support::Backend::Sqlite).await;
                }
            }
        )*
    };
}

mod conformance;
mod crash;
mod definitions;
mod engine;
mod external;
mod gaps;
mod kinds;
mod leases;
mod live_graph;
mod ownership;
mod steps;
mod support;
mod trigger_storage;
mod triggers;
mod watching;
