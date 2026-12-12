//! Script workflow data: a script's declared outline.
//!
//! A script decides its child tasks while it runs, so a definition cannot list them. A script may
//! still declare the steps it expects to create, keyed as its `wf.*` calls key them, so a preview
//! can show the shape of a run before it starts.

use serde::{Deserialize, Serialize};

/// One child a script declares it creates.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutlineStep {
    /// The child's key, as the script's `wf.*` call passes it.
    pub key: String,
    /// The child's kind: `agent`, `step`, `call`, `map`, `wait`, `sleep`, or a plugin task kind
    /// such as `shell.exec`.
    pub kind: String,
    /// Keys of declared children whose outputs this one uses.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub needs: Vec<String>,
    /// A display label; the key when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

/// The children a script declares, in the order it creates them.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ScriptOutline {
    /// The declared children.
    pub steps: Vec<OutlineStep>,
}
