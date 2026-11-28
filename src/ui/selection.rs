//! Shared ordered multi-selection model (`ListSelection`) used by both the SFTP File Manager
//! and the SSH Host Vault / Batch Connect workflows.

use std::collections::HashSet;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MarqueeModifierMode {
    Replace,
    Additive,
    ToggleInvert,
}

impl From<gpui_kit::Modifiers> for MarqueeModifierMode {
    fn from(mods: gpui_kit::Modifiers) -> Self {
        let toggle = if cfg!(target_os = "macos") {
            mods.platform
        } else {
            mods.control
        };
        if mods.shift {
            Self::Additive
        } else if toggle {
            Self::ToggleInvert
        } else {
            Self::Replace
        }
    }
}

#[derive(Default, Clone, Debug, PartialEq, Eq)]
pub struct ListSelection {
    selected: Vec<String>,
    anchor: Option<String>,
}

impl ListSelection {
    pub fn is_empty(&self) -> bool {
        self.selected.is_empty()
    }

    pub fn len(&self) -> usize {
        self.selected.len()
    }

    pub fn contains(&self, id: &str) -> bool {
        self.selected.iter().any(|item| item == id)
    }

    pub fn single_selected(&self) -> Option<&str> {
        (self.selected.len() == 1).then(|| self.selected[0].as_str())
    }

    pub fn clear(&mut self) {
        self.selected.clear();
        self.anchor = None;
    }

    pub fn select_only(&mut self, id: impl Into<String>) {
        let id = id.into();
        self.selected.clear();
        self.selected.push(id.clone());
        self.anchor = Some(id);
    }

    pub fn toggle(&mut self, id: impl Into<String>) {
        let id = id.into();
        if let Some(pos) = self.selected.iter().position(|item| item == &id) {
            self.selected.remove(pos);
            if self.anchor.as_deref() == Some(id.as_str()) {
                self.anchor = self.selected.last().cloned();
            }
        } else {
            self.selected.push(id.clone());
            self.anchor = Some(id);
        }
    }

    pub fn select_range(&mut self, ordered_ids: &[String], target_id: &str) {
        let Some(target_ix) = ordered_ids.iter().position(|id| id == target_id) else {
            return;
        };
        let anchor_ix = self
            .anchor
            .as_deref()
            .and_then(|anchor| ordered_ids.iter().position(|id| id == anchor))
            .unwrap_or(target_ix);
        let (start, end) = if anchor_ix <= target_ix {
            (anchor_ix, target_ix)
        } else {
            (target_ix, anchor_ix)
        };
        self.selected.clear();
        for id in &ordered_ids[start..=end] {
            if !self.contains(id) {
                self.selected.push(id.clone());
            }
        }
        if self.anchor.is_none() {
            self.anchor = Some(target_id.to_string());
        }
    }

    pub fn select_all(&mut self, ordered_ids: &[String]) {
        self.selected.clear();
        let mut seen = HashSet::with_capacity(ordered_ids.len());
        for id in ordered_ids {
            if seen.insert(id.as_str()) {
                self.selected.push(id.clone());
            }
        }
        if self.anchor.is_none() {
            self.anchor = self.selected.first().cloned();
        }
    }

    pub fn apply_marquee(
        &mut self,
        base: &ListSelection,
        ordered_ids: &[String],
        hit_ids: &[String],
        mode: MarqueeModifierMode,
    ) {
        let mut included: HashSet<_> = hit_ids.iter().collect();
        if mode != MarqueeModifierMode::Replace {
            for id in &base.selected {
                if !included.insert(id) && mode == MarqueeModifierMode::ToggleInvert {
                    included.remove(id);
                }
            }
        }
        self.selected = ordered_ids
            .iter()
            .filter(|id| included.remove(id))
            .cloned()
            .collect();
        self.anchor = base
            .anchor
            .as_ref()
            .filter(|id| mode != MarqueeModifierMode::Replace && self.contains(id))
            .cloned()
            .or_else(|| self.selected.first().cloned());
    }

    /// Prepares selection when right-clicking `id`:
    /// - If `id` is already part of the current selection, preserves the multi-selection intact.
    /// - Otherwise switches selection exclusively to `id`.
    pub fn prepare_context_menu(&mut self, id: &str) {
        if !self.contains(id) {
            self.select_only(id);
        }
    }

    pub(super) fn selected_set(&self) -> HashSet<&str> {
        self.selected.iter().map(String::as_str).collect()
    }

    /// Returns currently selected IDs sorted in `ordered_ids` visual order (ignoring stale IDs).
    pub fn ordered_selected(&self, ordered_ids: &[String]) -> Vec<String> {
        if self.selected.is_empty() {
            return Vec::new();
        }
        let active = self.selected_set();
        let mut seen = HashSet::with_capacity(active.len());
        ordered_ids
            .iter()
            .filter(|id| active.contains(id.as_str()) && seen.insert(id.as_str()))
            .cloned()
            .collect()
    }

    /// Prunes any selected IDs that no longer exist in `ordered_ids` (e.g. after directory refresh).
    pub fn retain_existing(&mut self, ordered_ids: &[String]) {
        let existing: HashSet<&str> = ordered_ids.iter().map(String::as_str).collect();
        self.selected.retain(|id| existing.contains(id.as_str()));
        if self
            .anchor
            .as_deref()
            .is_some_and(|anchor| !existing.contains(anchor))
        {
            self.anchor = self.selected.last().cloned();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(slice: &[&str]) -> Vec<String> {
        slice.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn marquee_uses_the_press_snapshot_and_keeps_visual_order_and_anchor() {
        use MarqueeModifierMode::*;
        let order = ids(&["a", "b", "c", "b", "d"]);
        let mut base = ListSelection::default();
        base.select_only("d");
        base.toggle("b");
        let hits = ids(&["c", "a", "b", "c", "gone"]);
        let mut sel = base.clone();
        for (mode, expected, anchor) in [
            (Replace, ids(&["a", "b", "c"]), "a"),
            (Additive, ids(&["a", "b", "c", "d"]), "b"),
            (ToggleInvert, ids(&["a", "c", "d"]), "a"),
        ] {
            for _ in 0..2 {
                sel.apply_marquee(&base, &order, &hits, mode);
                assert_eq!(sel.selected, expected);
                assert_eq!(sel.anchor.as_deref(), Some(anchor));
            }
            sel.apply_marquee(&base, &order, &[], mode);
            if mode == Replace {
                assert!(sel.is_empty() && sel.anchor.is_none());
            } else {
                assert_eq!(sel.selected, ids(&["b", "d"]));
                assert_eq!(sel.anchor, base.anchor);
            }
        }
    }

    #[test]
    fn selection_supports_single_toggle_range_context_and_ordered_retention() {
        let order = ids(&["a", "b", "c", "d", "e"]);
        let mut sel = ListSelection::default();
        assert!(sel.is_empty());

        sel.select_only("b");
        assert_eq!(sel.ordered_selected(&order), ids(&["b"]));
        assert_eq!(sel.single_selected(), Some("b"));

        // Shift+Click range from anchor `b` to `d`
        sel.select_range(&order, "d");
        assert_eq!(sel.ordered_selected(&order), ids(&["b", "c", "d"]));
        assert_eq!(sel.single_selected(), None);

        // Ctrl/Cmd+Click toggle `a` on and `c` off -> ordered output follows `order`, not click order
        sel.toggle("a");
        sel.toggle("c");
        assert_eq!(sel.ordered_selected(&order), ids(&["a", "b", "d"]));

        // Right-clicking an already selected item preserves multi-selection
        sel.prepare_context_menu("d");
        assert_eq!(sel.ordered_selected(&order), ids(&["a", "b", "d"]));

        // Right-clicking an unselected item switches to single selection
        sel.prepare_context_menu("e");
        assert_eq!(sel.ordered_selected(&order), ids(&["e"]));

        // Select all + retain after refresh removes deleted items
        sel.select_all(&order);
        assert_eq!(sel.len(), 5);
        let refreshed = ids(&["a", "c", "e"]);
        sel.retain_existing(&refreshed);
        assert_eq!(sel.ordered_selected(&refreshed), ids(&["a", "c", "e"]));

        sel.clear();
        assert!(sel.is_empty());
    }
}
