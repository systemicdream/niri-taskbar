//! Translating a button dropped somewhere new on the taskbar into Niri actions.

use std::collections::BTreeSet;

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

/// Works out the Niri actions needed to move the `dragged` window into the column of the `onto`
/// window, below the windows already there.
///
/// `tiles` is every window as Niri has them, in any order.
pub fn stack(tiles: &[Tile], dragged: u64, onto: u64) -> Vec<Action> {
    let Some((workspace_id, column, alone)) = locate(tiles, dragged) else {
        return Vec::new();
    };
    let Some((onto_workspace_id, target, _)) = locate(tiles, onto) else {
        return Vec::new();
    };
    if workspace_id != onto_workspace_id || column == target {
        return Vec::new();
    }

    let mut actions = vec![Action::FocusWindow { id: dragged }];

    // Niri only moves a window into the column next to it, and only if it's in a column by itself,
    // so take the window out of its column if need be, then move it alongside the target.
    let id = Some(dragged);
    if target > column {
        // Taking the window out to the right pushes the target along by one.
        let (from, target) = if alone {
            (column, target)
        } else {
            actions.push(Action::ConsumeOrExpelWindowRight { id });
            (column + 1, target + 1)
        };
        if from != target - 1 {
            actions.push(Action::MoveColumnToIndex { index: target - 1 });
        }
        actions.push(Action::ConsumeOrExpelWindowRight { id });
    } else {
        // Taking the window out to the left leaves it where its column was.
        if !alone {
            actions.push(Action::ConsumeOrExpelWindowLeft { id });
        }
        if column != target + 1 {
            actions.push(Action::MoveColumnToIndex { index: target + 1 });
        }
        actions.push(Action::ConsumeOrExpelWindowLeft { id });
    }

    actions
}

/// Works out the Niri actions needed to move the `dragged` window out of its column and into a new
/// one, just after the columns of the windows in `before`.
///
/// `tiles` is every window as Niri has them, in any order.
pub fn unstack(tiles: &[Tile], dragged: u64, before: &[u64]) -> Vec<Action> {
    let Some((workspace_id, column, alone)) = locate(tiles, dragged) else {
        return Vec::new();
    };

    let columns_before: BTreeSet<usize> = before
        .iter()
        .filter_map(|&id| locate(tiles, id))
        .filter(|&(ws, c, _)| ws == workspace_id && !(alone && c == column))
        .map(|(_, c, _)| c)
        .collect();
    let index = columns_before.len() + 1;

    let id = Some(dragged);
    let mut actions = vec![Action::FocusWindow { id: dragged }];
    let from = if alone {
        // The other windows in the column must have gone away during the drag.
        column
    } else if index <= column {
        actions.push(Action::ConsumeOrExpelWindowLeft { id });
        column
    } else {
        actions.push(Action::ConsumeOrExpelWindowRight { id });
        column + 1
    };
    if from != index {
        actions.push(Action::MoveColumnToIndex { index });
    }

    actions
}

/// Returns the workspace and column of a window in the scrolling layout, and whether it's the only
/// window in that column.
fn locate(tiles: &[Tile], id: u64) -> Option<(u64, usize, bool)> {
    let tile = tiles.iter().find(|t| t.id == id)?;
    let workspace_id = tile.workspace_id?;
    let (column, _) = tile.pos?;
    let alone = !tiles.iter().any(|t| {
        t.id != id
            && t.workspace_id == Some(workspace_id)
            && t.pos.is_some_and(|(c, _)| c == column)
    });

    Some((workspace_id, column, alone))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Performs actions the way Niri does on a workspace, given as a list of columns.
    fn simulate(mut columns: Vec<Vec<u64>>, actions: Vec<Action>) -> Vec<Vec<u64>> {
        let mut focused = 0;
        let find = |columns: &[Vec<u64>], id: u64| {
            let column = columns.iter().position(|c| c.contains(&id)).unwrap();
            let tile = columns[column].iter().position(|&w| w == id).unwrap();
            (column, tile)
        };

        for action in actions {
            match action {
                Action::FocusWindow { id } => focused = id,
                Action::MoveColumnToIndex { index } => {
                    let (column, _) = find(&columns, focused);
                    let moved = columns.remove(column);
                    columns.insert(index - 1, moved);
                }
                Action::ConsumeOrExpelWindowLeft { id: Some(id) } => {
                    let (column, tile) = find(&columns, id);
                    if columns[column].len() > 1 {
                        columns[column].remove(tile);
                        columns.insert(column, vec![id]);
                    } else if column > 0 {
                        columns.remove(column);
                        columns[column - 1].push(id);
                    }
                }
                Action::ConsumeOrExpelWindowRight { id: Some(id) } => {
                    let (column, tile) = find(&columns, id);
                    if columns[column].len() > 1 {
                        columns[column].remove(tile);
                        columns.insert(column + 1, vec![id]);
                    } else if column + 1 < columns.len() {
                        columns.remove(column);
                        columns[column].push(id);
                    }
                }
                action => panic!("unexpected action {action:?}"),
            }
        }

        columns
    }

    fn tiles(columns: &[Vec<u64>]) -> Vec<Tile> {
        columns
            .iter()
            .enumerate()
            .flat_map(|(c, ids)| {
                ids.iter()
                    .enumerate()
                    .map(move |(t, &id)| tile(id, c + 1, t + 1))
            })
            .collect()
    }

    fn layout() -> Vec<Vec<u64>> {
        vec![vec![1], vec![2, 3], vec![4], vec![5, 6, 7], vec![8]]
    }

    #[test]
    fn stacking_any_window_onto_any_other() {
        for dragged in 1..=8 {
            for onto in 1..=8 {
                let layout = layout();
                let actions = stack(&tiles(&layout), dragged, onto);

                let mut expected = layout.clone();
                let target = layout.iter().position(|c| c.contains(&onto)).unwrap();
                if layout[target].contains(&dragged) {
                    assert!(actions.is_empty());
                } else {
                    expected
                        .iter_mut()
                        .for_each(|c| c.retain(|&w| w != dragged));
                    expected[target].push(dragged);
                    expected.retain(|c| !c.is_empty());
                }
                assert_eq!(simulate(layout, actions), expected, "{dragged} onto {onto}");
            }
        }
    }

    #[test]
    fn unstacking_to_anywhere() {
        // Window 8 is alone in its column, which happens if the rest of a stack closes mid-drag.
        for dragged in [2, 3, 5, 6, 7, 8] {
            for gap in 0..=5 {
                let layout = layout();
                let before = layout[..gap].concat();
                let actions = unstack(&tiles(&layout), dragged, &before);

                let mut expected = layout.clone();
                expected
                    .iter_mut()
                    .for_each(|c| c.retain(|&w| w != dragged));
                expected.insert(gap, vec![dragged]);
                expected.retain(|c| !c.is_empty());
                assert_eq!(simulate(layout, actions), expected, "{dragged} to {gap}");
            }
        }
    }

    #[test]
    fn stacking_skips_unneeded_moves() {
        assert_eq!(
            debug(stack(&columns(), 1, 2)),
            [
                "FocusWindow { id: 1 }",
                "ConsumeOrExpelWindowRight { id: Some(1) }"
            ]
        );
    }

    #[test]
    fn floating_windows_and_other_workspaces_are_not_stacked() {
        let mut layout = columns();
        layout.push(Tile {
            id: 4,
            workspace_id: WS,
            pos: None,
        });
        layout.push(Tile {
            id: 9,
            workspace_id: Some(2),
            pos: Some((1, 1)),
        });

        assert!(stack(&layout, 4, 1).is_empty());
        assert!(stack(&layout, 1, 4).is_empty());
        assert!(stack(&layout, 9, 2).is_empty());
        assert!(unstack(&layout, 4, &[1]).is_empty());

        // Neither counts towards where an unstacked window goes.
        let mut layout = stacked();
        layout.push(tile(9, 1, 1));
        layout[3].workspace_id = Some(2);
        assert_eq!(
            debug(unstack(&layout, 1, &[9])),
            [
                "FocusWindow { id: 1 }",
                "ConsumeOrExpelWindowLeft { id: Some(1) }"
            ]
        );
    }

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
