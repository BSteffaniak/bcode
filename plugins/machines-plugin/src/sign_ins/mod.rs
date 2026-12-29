//! What agents and providers sign in with on machines, whichever those are.
//!
//! The plugin that owns an agent finds its sign-ins and packs one, through `agent-sign-in/v1`. This
//! chooses by the user's rules which machine gets which, and in which way, and places it there.
pub mod bring;
pub mod consent;
pub mod found;
pub mod older;
mod packing;
pub mod place;
pub mod plan;
pub mod rules;
pub mod shared;
pub mod there;
