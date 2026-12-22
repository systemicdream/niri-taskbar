//! The columns of buttons on the taskbar.

use std::{cell::RefCell, collections::BTreeMap, rc::Rc};

use waybar_cffi::gtk::{self as gtk, prelude::Cast};

use crate::niri::Window;

/// Identifies the taskbar column a window's button goes in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ColumnKey {
    /// A column in a workspace's scrolling layout.
    Tiled { workspace_id: u64, column: usize },
    /// Anything else, such as a floating window, gets a column to itself.
    Own(u64),
}

impl ColumnKey {
    pub fn of(window: &Window) -> Self {
        match (window.workspace_id, window.layout.pos_in_scrolling_layout) {
            (Some(workspace_id), Some((column, _))) => Self::Tiled {
                workspace_id,
                column,
            },
            _ => Self::Own(window.id),
        }
    }

    /// Returns whether a window in this column could be moved into the `other` column.
    pub fn can_stack_onto(&self, other: &Self) -> bool {
        match (self, other) {
            (
                Self::Tiled {
                    workspace_id: a, ..
                },
                Self::Tiled {
                    workspace_id: b, ..
                },
            ) => a == b && self != other,
            _ => false,
        }
    }
}

/// The boxes that stack the buttons of each column, shared with the buttons so they know what
/// they're being dragged over.
#[derive(Debug, Clone, Default)]
pub struct Columns(Rc<RefCell<BTreeMap<ColumnKey, gtk::Box>>>);

impl Columns {
    pub fn keys(&self) -> Vec<ColumnKey> {
        self.0.borrow().keys().copied().collect()
    }

    /// Returns the box for the given column, creating it if it doesn't exist.
    pub fn get_or_insert_with(&self, key: ColumnKey, new: impl FnOnce() -> gtk::Box) -> gtk::Box {
        self.0.borrow_mut().entry(key).or_insert_with(new).clone()
    }

    pub fn remove(&self, key: &ColumnKey) -> Option<gtk::Box> {
        self.0.borrow_mut().remove(key)
    }

    /// Returns the column that the given widget is the box for.
    pub fn key_of(&self, widget: &gtk::Widget) -> Option<ColumnKey> {
        self.0
            .borrow()
            .iter()
            .find(|(_, column)| column.upcast_ref::<gtk::Widget>() == widget)
            .map(|(key, _)| *key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_only_stack_onto_other_columns_of_their_workspace() {
        let tiled = |workspace_id, column| ColumnKey::Tiled {
            workspace_id,
            column,
        };

        assert!(tiled(1, 1).can_stack_onto(&tiled(1, 2)));
        assert!(!tiled(1, 1).can_stack_onto(&tiled(1, 1)));
        assert!(!tiled(1, 1).can_stack_onto(&tiled(2, 2)));
        assert!(!tiled(1, 1).can_stack_onto(&ColumnKey::Own(5)));
        assert!(!ColumnKey::Own(5).can_stack_onto(&tiled(1, 1)));
    }
}
