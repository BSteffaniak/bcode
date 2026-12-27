//! Behaviour of the plugin as the host sees it: against a stand-in for `opencode`, and, ignored by
//! default, against the installed program.
#![cfg(unix)]

mod fake;
mod native;
mod support;
