//! The cells of a projected scene, crossing as runs of one style.
//!
//! A cell with its style is some 180 bytes of JSON, so a scene of an ordinary terminal would not
//! fit one answer. Runs cost little more than the text on the screen.

use super::contract::{CellRun, CellRunShow};
use bmux_plugin::RenderOp;
use bmux_plugin::surface::embedded::{EmbeddedSurface, EmbeddedSurfaceLimits};
use bmux_presentation_scene::paint::RenderStyle;
use bmux_presentation_scene::scene::{CellBlock, SceneCell, SceneSymbol};
use std::collections::HashMap;

/// A scene whose blocks of cells are empty, and their cells.
pub(super) struct Packed {
    pub(super) scene: EmbeddedSurface,
    pub(super) styles: Vec<RenderStyle>,
    pub(super) cells: Vec<CellRun>,
}

pub(super) fn pack(scene: &EmbeddedSurface) -> Packed {
    let mut scene = scene.clone();
    let mut styles = Vec::new();
    let mut known = HashMap::new();
    let mut runs: Vec<CellRun> = Vec::new();
    for cell in blocks(&mut scene).flat_map(|block| std::mem::take(&mut block.cells)) {
        let style = *known.entry(cell.style).or_insert_with(|| {
            styles.push(cell.style);
            // A scene has at most `max_cells` cells.
            u32::try_from(styles.len() - 1).unwrap_or(u32::MAX)
        });
        let last = runs.last_mut().filter(|run| run.style == style);
        let show = match (cell.symbol, last.map(|run| &mut run.show)) {
            (Some(SceneSymbol::Char(character)), Some(CellRunShow::Characters(shown))) => {
                shown.push(character);
                continue;
            }
            (None, Some(CellRunShow::Transparent(count))) => {
                *count += 1;
                continue;
            }
            (Some(SceneSymbol::Char(character)), _) => CellRunShow::Characters(character.into()),
            (Some(SceneSymbol::Cluster(cluster)), _) => CellRunShow::Cluster(cluster.into()),
            (None, _) => CellRunShow::Transparent(1),
        };
        runs.push(CellRun { style, show });
    }
    Packed {
        scene,
        styles,
        cells: runs,
    }
}

/// The scene with its cells, unless they are not exactly those of its blocks. The sender is not
/// trusted: no more cells are made than a scene may have.
pub(super) fn unpack(packed: Packed) -> Option<EmbeddedSurface> {
    let Packed {
        mut scene,
        styles,
        cells: runs,
    } = packed;
    let mut left = EmbeddedSurfaceLimits::default().max_cells;
    let mut cells = Vec::new();
    for run in runs {
        let style = *styles.get(usize::try_from(run.style).ok()?)?;
        let count = match &run.show {
            CellRunShow::Characters(characters) => characters.chars().count(),
            CellRunShow::Cluster(_) => 1,
            CellRunShow::Transparent(count) => usize::try_from(*count).ok()?,
        };
        left = left.checked_sub(count)?;
        match run.show {
            CellRunShow::Characters(characters) => cells.extend(
                characters
                    .chars()
                    .map(|character| SceneCell::new(character, style)),
            ),
            CellRunShow::Cluster(cluster) => cells.push(SceneCell::cluster(cluster, style)),
            CellRunShow::Transparent(_) => cells.extend(std::iter::repeat_n(
                SceneCell {
                    symbol: None,
                    style,
                },
                count,
            )),
        }
    }
    let mut cells = cells.into_iter();
    for block in blocks(&mut scene) {
        let size = usize::from(block.width) * usize::from(block.height);
        if !block.cells.is_empty() || size > cells.len() {
            return None;
        }
        block.cells = cells.by_ref().take(size).collect();
    }
    (cells.len() == 0).then_some(scene)
}

fn blocks(scene: &mut EmbeddedSurface) -> impl Iterator<Item = &mut CellBlock> {
    scene.surface.ops.iter_mut().filter_map(|op| match op {
        RenderOp::Cells(block) => Some(block),
        _ => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use bmux_presentation_scene::paint::RenderColor;

    fn scene(width: u16, height: u16, cells: Vec<SceneCell>) -> EmbeddedSurface {
        let block = CellBlock {
            x: 0,
            y: 0,
            width,
            height,
            cells,
        };
        EmbeddedSurface {
            width,
            height,
            surface: bmux_plugin::surface::PluginSurface::layout(
                bmux_plugin::surface::PluginSurfaceId::new("owner", "surface", [7; 16]),
                1,
                bmux_plugin::layout::PluginLayoutId::new("owner", "layout"),
                vec![RenderOp::Cells(block)],
            ),
            frame: bmux_plugin::surface::embedded::EmbeddedFrame::default(),
        }
    }

    fn colored(index: u8) -> RenderStyle {
        RenderStyle {
            fg: Some(RenderColor::Indexed(index)),
            ..RenderStyle::new()
        }
    }

    #[test]
    fn a_scene_comes_back_as_it_was() {
        let sent = scene(
            3,
            3,
            vec![
                SceneCell::new('a', colored(1)),
                SceneCell::new('b', colored(1)),
                SceneCell::new('c', colored(2)),
                SceneCell::new('界', colored(2)),
                SceneCell::transparent(),
                SceneCell::new('d', colored(1)),
                SceneCell::cluster("e\u{301}", colored(1)),
                SceneCell::transparent(),
                SceneCell::transparent(),
            ],
        );
        let packed = pack(&sent);
        assert_eq!(packed.styles.len(), 3);
        assert_eq!(packed.cells.len(), 6);
        assert_eq!(unpack(packed), Some(sent));
    }

    /// A sender cannot make the host allocate more than a scene may have, nor leave cells out.
    #[test]
    fn cells_that_are_not_those_of_the_scene_are_refused() {
        let sent = scene(2, 1, vec![SceneCell::transparent(); 2]);
        for show in [
            CellRunShow::Transparent(1),
            CellRunShow::Transparent(3),
            CellRunShow::Transparent(u32::MAX),
            CellRunShow::Cluster("e".to_owned()),
        ] {
            let mut packed = pack(&sent);
            packed.cells[0].show = show;
            assert_eq!(unpack(packed), None);
        }
        let mut packed = pack(&sent);
        packed.cells[0].style = 1;
        assert_eq!(unpack(packed), None);
    }

    /// A screen full of text in changing colors, on a terminal larger than most.
    #[test]
    fn the_scene_of_a_large_terminal_fits_one_answer() {
        let (width, height) = (300, 100);
        let cells = (0..u32::from(width) * u32::from(height)).map(|cell| {
            let letter = char::from(b'a' + u8::try_from(cell % 26).unwrap());
            SceneCell::new(letter, colored(u8::try_from(cell / 6 % 16).unwrap()))
        });
        let scene = scene(width, height, cells.collect());
        let resource = uuid::Uuid::nil();
        let projection = super::super::Response::Projection(Box::new(super::super::Projection {
            action: crate::tui::PluginTuiAction::None,
            resource,
            revision: 1,
            scene,
            logical_height: height,
            focused_rows: None,
            field: None,
            page: None,
        }));
        let answer = projection
            .frame(super::super::contract::OP_PREPARE.as_str())
            .unwrap();
        assert!(crate::fits_one_operation(&answer), "{}", answer.len());
    }
}
