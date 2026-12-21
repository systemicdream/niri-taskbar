//! Translating a button dropped somewhere new on the taskbar into Niri actions.

use niri_ipc::Action;

/// A window as shown on the taskbar.
#[derive(Debug, Clone, Copy)]
pub struct Tile {
    pub id: u64,
    pub workspace_id: Option<u64>,
    /// The (column, tile) position of the window, both starting from 1, or `None` if the window
    /// isn't in the scrolling layout (for example, because it's floating).
    pub pos: Option<(usize, usize)>,
}

/// Works out the Niri actions needed to move the `dragged` window to where its button was dropped.
///
/// `order` is the order of the buttons after the drop. The taskbar shows each Niri column as a
/// group of buttons, so a drop can move the dragged window's column among the others, move the
/// window within its column, or both. Niri can only move windows in the scrolling layout, and only
/// within their workspace, so other windows are ignored.
///
/// The actions apply to the focused window, so the dragged window is focused first.
pub fn plan(order: &[Tile], dragged: u64) -> Vec<Action> {
    let Some(&Tile {
        workspace_id: Some(workspace_id),
        pos: Some((column, tile)),
        ..
    }) = order.iter().find(|t| t.id == dragged)
    else {
        return Vec::new();
    };

    // The tiled windows on the same workspace, in their new order.
    let new: Vec<(u64, (usize, usize))> = order
        .iter()
        .filter(|t| t.workspace_id == Some(workspace_id))
        .filter_map(|t| t.pos.map(|pos| (t.id, pos)))
        .collect();

    let mut actions = Vec::new();

    // Where the dragged window's column now is among the columns, counting from 1.
    let mut columns: Vec<usize> = Vec::new();
    for &(_, (c, _)) in &new {
        if !columns.contains(&c) {
            columns.push(c);
        }
    }
    if let Some(index) = columns.iter().position(|&c| c == column).map(|i| i + 1) {
        if index != column {
            actions.push(Action::MoveColumnToIndex { index });
        }
    }

    // How many of the other windows in the column should be above the dragged window, and how
    // many were.
    let mates = || {
        new.iter()
            .filter(move |&&(id, (c, _))| id != dragged && c == column)
    };
    let position = new.iter().position(|&(id, _)| id == dragged).unwrap_or(0);
    let above = mates()
        .filter(|&&(id, _)| new[..position].iter().any(|&(before, _)| before == id))
        .count();
    let was_above = mates().filter(|&&(_, (_, t))| t < tile).count();
    if above > was_above {
        actions.extend((was_above..above).map(|_| Action::MoveWindowDown {}));
    } else {
        actions.extend((above..was_above).map(|_| Action::MoveWindowUp {}));
    }

    if !actions.is_empty() {
        actions.insert(0, Action::FocusWindow { id: dragged });
    }
    actions
}

#[cfg(test)]
mod tests {
    use super::*;

    // The taskbar keeps each column's buttons together, so the orders used here do too.

    const WS: Option<u64> = Some(1);

    fn tile(id: u64, column: usize, tile: usize) -> Tile {
        Tile {
            id,
            workspace_id: WS,
            pos: Some((column, tile)),
        }
    }

    /// Lays out windows in the given (new) order, using a table of their real positions.
    fn order(ids: &[u64], layout: &[Tile]) -> Vec<Tile> {
        ids.iter()
            .map(|id| *layout.iter().find(|t| t.id == *id).unwrap())
            .collect()
    }

    fn debug(actions: Vec<Action>) -> Vec<String> {
        actions.iter().map(|a| format!("{a:?}")).collect()
    }

    /// Three single-window columns: 1, 2 and 3.
    fn columns() -> Vec<Tile> {
        vec![tile(1, 1, 1), tile(2, 2, 1), tile(3, 3, 1)]
    }

    /// Column 1 holds windows 1 and 2 (top to bottom), column 2 holds window 3.
    fn stacked() -> Vec<Tile> {
        vec![tile(1, 1, 1), tile(2, 1, 2), tile(3, 2, 1)]
    }

    #[test]
    fn moving_a_column_right() {
        let layout = columns();
        assert_eq!(
            debug(plan(&order(&[2, 3, 1], &layout), 1)),
            ["FocusWindow { id: 1 }", "MoveColumnToIndex { index: 3 }"]
        );
        assert_eq!(
            debug(plan(&order(&[2, 1, 3], &layout), 1)),
            ["FocusWindow { id: 1 }", "MoveColumnToIndex { index: 2 }"]
        );
    }

    #[test]
    fn moving_a_column_left() {
        let layout = columns();
        assert_eq!(
            debug(plan(&order(&[3, 1, 2], &layout), 3)),
            ["FocusWindow { id: 3 }", "MoveColumnToIndex { index: 1 }"]
        );
        assert_eq!(
            debug(plan(&order(&[1, 3, 2], &layout), 3)),
            ["FocusWindow { id: 3 }", "MoveColumnToIndex { index: 2 }"]
        );
    }

    #[test]
    fn dropping_in_the_same_place_does_nothing() {
        assert!(plan(&columns(), 2).is_empty());
    }

    #[test]
    fn moving_within_a_column() {
        let layout = stacked();
        assert_eq!(
            debug(plan(&order(&[2, 1, 3], &layout), 2)),
            ["FocusWindow { id: 2 }", "MoveWindowUp"]
        );
        assert_eq!(
            debug(plan(&order(&[2, 1, 3], &layout), 1)),
            ["FocusWindow { id: 1 }", "MoveWindowDown"]
        );
    }

    #[test]
    fn moving_within_a_tall_column_takes_several_steps() {
        let layout = vec![tile(1, 1, 1), tile(2, 1, 2), tile(3, 1, 3)];
        assert_eq!(
            debug(plan(&order(&[2, 3, 1], &layout), 1)),
            ["FocusWindow { id: 1 }", "MoveWindowDown", "MoveWindowDown"]
        );
        assert_eq!(
            debug(plan(&order(&[3, 1, 2], &layout), 3)),
            ["FocusWindow { id: 3 }", "MoveWindowUp", "MoveWindowUp"]
        );
    }

    #[test]
    fn moving_a_stacked_window_moves_its_column() {
        let layout = stacked();
        assert_eq!(
            debug(plan(&order(&[3, 1, 2], &layout), 2)),
            ["FocusWindow { id: 2 }", "MoveColumnToIndex { index: 2 }"]
        );
    }

    #[test]
    fn moving_a_column_and_reordering_it_at_once() {
        let layout = stacked();
        assert_eq!(
            debug(plan(&order(&[3, 2, 1], &layout), 2)),
            [
                "FocusWindow { id: 2 }",
                "MoveColumnToIndex { index: 2 }",
                "MoveWindowUp"
            ]
        );
    }

    #[test]
    fn floating_windows_are_not_moved() {
        let mut layout = columns();
        layout.push(Tile {
            id: 4,
            workspace_id: WS,
            pos: None,
        });
        assert!(plan(&order(&[1, 2, 4, 3], &layout), 4).is_empty());

        // Floating windows don't count as neighbours either.
        assert_eq!(
            debug(plan(&order(&[2, 4, 1, 3], &layout), 1)),
            ["FocusWindow { id: 1 }", "MoveColumnToIndex { index: 2 }"]
        );
    }

    #[test]
    fn other_workspaces_are_ignored() {
        let mut layout = columns();
        layout.push(Tile {
            id: 9,
            workspace_id: Some(2),
            pos: Some((1, 1)),
        });

        // Dropped next to a window on another workspace, which can't be moved to.
        assert!(plan(&order(&[1, 2, 3, 9], &layout), 3).is_empty());
        assert!(plan(&order(&[9, 1, 2, 3], &layout), 9).is_empty());
        assert_eq!(
            debug(plan(&order(&[9, 2, 3, 1], &layout), 1)),
            ["FocusWindow { id: 1 }", "MoveColumnToIndex { index: 3 }"]
        );
    }
}
