//! The conversation as Bcode draws sessions, in whatever area it gets.
use std::{cell::RefCell, time::Instant};

use bmux_tui::{
    component::{
        Component, ComponentRevision, Constraints, LayoutCx, LayoutId, LayoutNode, LogicalSize,
    },
    paint::PaintCx,
};

use crate::{host::Transcript, panels::Pane};

/// Where the conversation of this panel is.
pub fn transcript_id(pane: &Pane) -> String {
    format!("machines.transcript.{pane:?}")
}

/// A transcript that fills its area. What the user does there goes to the transcript itself
/// ([`crate::MachinesUi::handle_event`]), as it also has to hear of a drag that leaves the area.
pub struct TranscriptArea<'a> {
    pub pane: Pane,
    pub transcript: Option<&'a RefCell<Box<dyn Transcript>>>,
    pub now: Instant,
}

impl Component for TranscriptArea<'_> {
    fn revision(&self) -> ComponentRevision {
        ComponentRevision::default()
    }

    fn layout(&self, constraints: Constraints, _cx: &mut LayoutCx) -> LayoutNode {
        let height = constraints.max_height().unwrap_or(0);
        LayoutNode::leaf(
            LayoutId::new(transcript_id(&self.pane)),
            constraints.constrain(LogicalSize::new(constraints.max_width(), height)),
        )
    }

    fn paint(&self, _layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
        if let Some(transcript) = self.transcript {
            transcript.borrow_mut().paint(cx, self.now);
        }
    }
}
