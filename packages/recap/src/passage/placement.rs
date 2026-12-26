//! Which passages may keep a supporting illustration, and where a kept one stays.
//!
//! An illustration belongs to the explanation beside which the previous revision shows it.
//! Its time range only locates its chapter, so it never decides the passage.
use crate::{
    contracts::{Block, RecapDocument, Section},
    illustrations::{keep_one_placement, shows},
    passage_contracts::{Passage, SourceUnit},
};

/// How strongly a unit supports some blocks: distinct spoken evidence, which one unit owns,
/// before evidence that adjacent units can share.
fn support(unit: &SourceUnit, blocks: &[&Block]) -> (usize, usize) {
    let cited: Vec<_> = unit
        .primary
        .evidence
        .iter()
        .filter(|evidence| {
            blocks
                .iter()
                .any(|block| block.evidence_ids.contains(&evidence.id))
        })
        .collect();
    let spoken = cited
        .iter()
        .filter(|evidence| !evidence.transcript_segment_ids.is_empty())
        .count();
    (spoken, cited.len())
}

/// The unit that best supports a block, the first of equals.
fn best_unit(units: &[SourceUnit], block: &Block) -> Option<(usize, (usize, usize))> {
    units
        .iter()
        .map(|unit| support(unit, &[block]))
        .enumerate()
        .rev()
        .max_by_key(|(_, support)| *support)
        .filter(|(_, support)| support.1 > 0)
}

/// The section of the previous revision that a unit continues. A chapter over several
/// passages continues in each of them.
pub(super) fn previous_section<'a>(
    unit: &SourceUnit,
    previous: &'a RecapDocument,
) -> Option<&'a Section> {
    let passage = format!("passage-{}", unit.id);
    previous
        .sections
        .iter()
        .find(|section| section.id == passage)
        .or_else(|| {
            previous
                .sections
                .iter()
                .map(|section| {
                    (
                        section,
                        support(unit, &section.blocks.iter().collect::<Vec<_>>()),
                    )
                })
                .filter(|(_, support)| support.1 > 0)
                .rev()
                .max_by_key(|(_, support)| *support)
                .map(|(section, _)| section)
        })
}

/// The unit whose passage shows an illustration in the previous revision.
fn home(units: &[SourceUnit], previous: &RecapDocument, id: &str) -> Option<usize> {
    let (blocks, position) = previous.sections.iter().find_map(|section| {
        let shown = section
            .blocks
            .iter()
            .position(|block| block.content.asset_ids().contains(&id))?;
        Some((&section.blocks, shown))
    })?;
    // A composed passage names its blocks. The source must agree, because windows can differ
    // under another policy.
    let own = units.iter().position(|unit| {
        let prefix = format!("passage-{}-", unit.id);
        let passage: Vec<_> = blocks
            .iter()
            .filter(|block| block.id.starts_with(&prefix))
            .collect();
        blocks[position].id.starts_with(&prefix) && support(unit, &passage).1 > 0
    });
    if own.is_some() {
        return own;
    }
    // Otherwise its own evidence decides, then the nearest text before it, or else after it.
    let nearest = || {
        blocks[..=position]
            .iter()
            .rev()
            .chain(&blocks[position + 1..])
            .filter_map(|block| best_unit(units, block))
    };
    nearest()
        .find(|(_, support)| support.0 > 0)
        .or_else(|| nearest().next())
        .map(|(index, _)| index)
}

/// Register each illustration with every unit whose previous section shows it. The unit's
/// assets then decide its images, instructions and validation alike.
pub(super) fn offer(
    document: &RecapDocument,
    previous: Option<&RecapDocument>,
    units: &mut [SourceUnit],
) {
    let sections: Vec<_> = units
        .iter()
        .map(|unit| previous.and_then(|previous| previous_section(unit, previous)))
        .collect();
    for asset in document
        .assets
        .iter()
        .filter(|asset| asset.illustration.is_some())
    {
        let mut offered: Vec<_> = (0..units.len())
            .filter(|index| {
                sections[*index].is_some_and(|section| shows(&section.blocks, &asset.id))
            })
            .collect();
        if offered.is_empty() {
            // A unit can continue only one of several short chapters. No illustration may
            // disappear without a passage that could have kept it.
            offered.extend(
                previous
                    .and_then(|previous| home(units, previous, &asset.id))
                    .or_else(|| {
                        units.iter().position(|unit| {
                            unit.primary.range.start_ms < asset.range.end_ms
                                && asset.range.start_ms < unit.primary.range.end_ms
                        })
                    }),
            );
        }
        for index in offered {
            units[index].primary.assets.push(asset.clone());
        }
    }
}

/// Keep each illustration once: where the previous revision shows it, if that passage still
/// names it, or else in the first passage that does.
pub(super) fn settle(
    document: &RecapDocument,
    previous: Option<&RecapDocument>,
    units: &[SourceUnit],
    passages: &mut [Passage],
) {
    let mut parts: Vec<_> = passages
        .iter_mut()
        .map(|passage| &mut passage.blocks)
        .collect();
    for asset in document
        .assets
        .iter()
        .filter(|asset| asset.illustration.is_some())
    {
        let home = previous.and_then(|previous| home(units, previous, &asset.id));
        keep_one_placement(&asset.id, home, &mut parts);
    }
}
