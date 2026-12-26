//! Completion of `/workflows <target>` from the hosted catalog and run list.

use std::sync::Arc;

use bcode_plugin_sdk::composer::{
    ComposerActivation, ComposerDocument, ComposerSearchRequest, ComposerSnapshotState,
};
use std::collections::BTreeMap;

use super::{Fixture, REVIEW, client};
use crate::completion::{CONTRIBUTION_ID, activate, search};
use crate::host::WorkflowHost;

fn request(text: &str) -> ComposerSearchRequest {
    let activation: ComposerActivation = activate(text, text.len()).expect("activates");
    ComposerSearchRequest {
        contribution_id: CONTRIBUTION_ID.into(),
        request_id: "search-1".into(),
        document: ComposerDocument {
            document_id: "composer".into(),
            revision: 3,
            text: text.into(),
            cursor: text.len(),
            selection: None,
        },
        activation,
        max_results: 16,
        interaction_state: BTreeMap::new(),
        action_id: None,
    }
}

/// The labels of a search for `text`, after checking the snapshot answers the request.
async fn labels(
    host: &Arc<WorkflowHost>,
    workspace: Option<std::path::PathBuf>,
    text: &str,
) -> Vec<String> {
    let request = request(text);
    let snapshot = search(Some(host), workspace, &request).await;
    snapshot.validate_for(&request).expect("a valid answer");
    assert_eq!(snapshot.state, ComposerSnapshotState::Ready);
    for candidate in &snapshot.candidates {
        assert_eq!(candidate.edit.replacement, candidate.label);
    }
    snapshot
        .candidates
        .into_iter()
        .map(|candidate| candidate.label)
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn the_argument_completes_workflow_names_and_run_ids() {
    let fixture = Fixture::new();
    fixture.definition("review", REVIEW);
    let host = fixture.host("daemon-a");
    let workspace = Some(fixture.workspace.clone());

    assert_eq!(
        labels(&host, workspace.clone(), "/workflows rev").await,
        vec!["review".to_owned()]
    );
    assert!(
        labels(&host, None, "/workflows rev").await.is_empty(),
        "a workspace's own entries need its workspace"
    );

    let run = client(&host)
        .start(&fixture.start("review"))
        .await
        .expect("start")
        .run_id;
    assert_eq!(
        labels(&host, workspace.clone(), "/workflows run-").await,
        vec![run.to_string()]
    );
    let everything = labels(&host, None, "/workflows ").await;
    assert!(everything.contains(&"review".to_owned()), "{everything:?}");
    assert!(everything.contains(&run.to_string()), "{everything:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_completed_name_opens_that_workflow_whatever_it_contains() {
    let fixture = Fixture::new();
    fixture.definition("env=prod", &REVIEW.replace("\"review\"", "\"env=prod\""));
    let host = fixture.host("daemon-a");
    for typed in ["/workflows env", "/workflows \"env"] {
        let request = request(typed);
        let snapshot = search(Some(&host), Some(fixture.workspace.clone()), &request).await;
        snapshot.validate_for(&request).expect("a valid answer");
        let [candidate] = &snapshot.candidates[..] else {
            panic!("one workflow matches {typed}: {snapshot:?}");
        };
        assert_eq!(candidate.label, "env=prod");
        let completed = format!("/workflows {}", candidate.edit.replacement);
        assert_eq!(candidate.edit.cursor, completed.len());

        let command = crate::open_command();
        let text = command.typed_arguments(&completed).expect("an argument");
        let args = command
            .resolve_arguments(BTreeMap::from([(
                bcode_command::arguments::RAW_ARGUMENTS.to_owned(),
                text,
            )]))
            .expect("the completed line matches the command");
        assert_eq!(args["target"], "env=prod");
    }
}
