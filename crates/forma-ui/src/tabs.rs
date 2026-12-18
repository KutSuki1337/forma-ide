//! Stable tab identity and independent editor state. The active model lives in
//! the event handler; inactive models remain owned here without serializing them.
use crate::model::Model;
use std::{
    path::{Path, PathBuf},
    time::Instant,
};
pub type TabId = u64;
const LIMIT: usize = 16;
struct Slot {
    id: TabId,
    parked: Option<Model>,
}
pub struct Brief {
    pub id: TabId,
    pub name: String,
    pub path: Option<PathBuf>,
    pub dirty: bool,
}
pub struct Strip {
    pub active: TabId,
    pub entries: Vec<Brief>,
}
impl Strip {
    pub fn single(m: &Model) -> Self {
        Self {
            active: 1,
            entries: vec![brief(1, m)],
        }
    }
}
fn brief(id: TabId, m: &Model) -> Brief {
    Brief {
        id,
        name: m.title(),
        path: m.path().map(Path::to_owned),
        dirty: m.unsaved(),
    }
}
pub struct Tabs {
    slots: Vec<Slot>,
    index: usize,
    next: TabId,
}
impl Tabs {
    pub fn new() -> Self {
        Self {
            slots: vec![Slot {
                id: 1,
                parked: None,
            }],
            index: 0,
            next: 2,
        }
    }
    pub fn active(&self) -> TabId {
        self.slots[self.index].id
    }
    fn refs<'a>(&'a self, m: &'a Model) -> impl Iterator<Item = (TabId, &'a Model)> + 'a {
        self.slots
            .iter()
            .map(move |s| (s.id, s.parked.as_ref().unwrap_or(m)))
    }
    pub fn strip(&self, m: &Model) -> Strip {
        Strip {
            active: self.active(),
            entries: self.refs(m).map(|(id, m)| brief(id, m)).collect(),
        }
    }
    pub fn has_dirty(&self, m: &Model) -> bool {
        self.refs(m).any(|(_, m)| m.unsaved())
    }
    pub fn cleared_paths(&self, m: &Model) -> Vec<PathBuf> {
        self.refs(m)
            .filter_map(|(_, m)| m.journal_to_clear())
            .collect()
    }
    pub fn matching(&self, m: &Model, p: &Path) -> Option<TabId> {
        self.refs(m)
            .find(|(_, m)| m.path() == Some(p))
            .map(|(id, _)| id)
    }
    pub fn parked_paths(&self) -> Vec<PathBuf> {
        self.slots
            .iter()
            .filter_map(|s| s.parked.as_ref()?.path().map(Path::to_owned))
            .collect()
    }
    pub fn select(&mut self, active: &mut Model, id: TabId) -> bool {
        let Some(index) = self.slots.iter().position(|s| s.id == id) else {
            return false;
        };
        if index == self.index {
            return true;
        }
        let Some(mut incoming) = self.slots[index].parked.take() else {
            return false;
        };
        incoming.copy_preferences(active);
        incoming.preedit.clear();
        incoming.overlay = None;
        active.preedit.clear();
        active.overlay = None;
        let old = std::mem::replace(active, incoming);
        self.slots[self.index].parked = Some(old);
        self.index = index;
        true
    }
    pub fn neighbor(&self, forward: bool) -> TabId {
        let n = self.slots.len();
        self.slots[if forward {
            (self.index + 1) % n
        } else {
            (self.index + n - 1) % n
        }]
        .id
    }
    pub fn add(&mut self, active: &mut Model, mut model: Model, reuse_blank: bool) -> bool {
        model.copy_preferences(active);
        if reuse_blank
            && self.slots.len() == 1
            && active.path().is_none()
            && !active.unsaved()
            && active.doc.len_bytes() == 0
        {
            *active = model;
            return true;
        }
        if self.slots.len() >= LIMIT {
            return false;
        }
        active.overlay = None;
        active.preedit.clear();
        let old = std::mem::replace(active, model);
        self.slots[self.index].parked = Some(old);
        self.index = self.slots.len();
        self.slots.push(Slot {
            id: self.next,
            parked: None,
        });
        self.next += 1;
        true
    }
    /// Reserve an unsaved output without changing focus or touching the active
    /// model. In particular this does not dismiss an active designer overlay.
    pub(crate) fn add_parked(&mut self, active: &Model, mut model: Model) -> bool {
        if self.slots.len() >= LIMIT {
            return false;
        }
        model.copy_preferences(active);
        self.slots.push(Slot {
            id: self.next,
            parked: Some(model),
        });
        self.next += 1;
        true
    }
    pub fn remove(&mut self, active: &mut Model, id: TabId) {
        let Some(index) = self.slots.iter().position(|s| s.id == id) else {
            return;
        };
        if self.slots.len() == 1 {
            let mut empty = Model::new();
            empty.copy_preferences(active);
            *active = empty;
            self.slots[0].id = self.next;
            self.next += 1;
            return;
        }
        if index == self.index {
            let next = if index > 0 { index - 1 } else { index + 1 };
            let id = self.slots[next].id;
            self.select(active, id);
        }
        self.slots.remove(index);
        if index < self.index {
            self.index -= 1;
        }
    }
    pub fn get_mut<'a>(&'a mut self, m: &'a mut Model, id: TabId) -> Option<&'a mut Model> {
        if self.active() == id {
            Some(m)
        } else {
            self.slots.iter_mut().find(|s| s.id == id)?.parked.as_mut()
        }
    }
    pub fn next_journal(&self, m: &Model) -> Option<(Instant, TabId)> {
        self.refs(m)
            .filter_map(|(id, m)| m.journal_at.map(|d| (d, id)))
            .min()
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn keeps_text_selection_history_scroll_and_stable_ids() {
        let mut m = Model::new();
        let mut t = Tabs::new();
        let first = t.active();
        m.insert("one\n二\nтри");
        m.select_to(4, false);
        m.first_row = 1;
        assert!(t.add(&mut m, Model::new(), false));
        let second = t.active();
        m.insert("two");
        assert!(t.select(&mut m, first));
        assert_eq!(m.cursor, 4);
        assert_eq!(m.first_row, 1);
        assert_eq!(m.doc.text(), "one\n二\nтри");
        m.history(true);
        assert_eq!(m.doc.text(), "");
        t.remove(&mut m, first);
        assert_eq!(t.active(), second);
        assert_eq!(m.doc.text(), "two");
        t.remove(&mut m, second);
        assert_ne!(t.active(), second);
        assert!(!m.doc.is_dirty());
    }
    #[test]
    fn parked_output_does_not_replace_active_editor_and_respects_the_cap() {
        use crate::model::Overlay;
        let mut active = Model::new();
        let mut tabs = Tabs::new();
        let source = tabs.active();
        active.insert("source document");
        active.select_to(1, false);
        active.select_to(6, true);
        active.overlay = Some(Overlay::FormDesigner);
        let mut output = Model::new();
        output.insert("<!doctype html>\n");
        assert!(tabs.add_parked(&active, output));
        let strip = tabs.strip(&active);
        let parked = strip.entries[1].id;
        assert_eq!(strip.active, source);
        assert_ne!(parked, source);
        assert!(strip.entries[1].dirty && strip.entries[1].path.is_none());
        assert_eq!(active.doc.text(), "source document");
        assert_eq!(active.range(), 1..6);
        assert!(matches!(active.overlay, Some(Overlay::FormDesigner)));
        while tabs.slots.len() < LIMIT {
            assert!(tabs.add_parked(&active, Model::new()));
        }
        let unallocated = tabs.next;
        assert!(!tabs.add_parked(&active, Model::new()));
        assert_eq!(tabs.slots.len(), LIMIT);
        assert_eq!(tabs.next, unallocated);
        assert_eq!(tabs.active(), source);
        assert_eq!(active.range(), 1..6);
        assert!(matches!(active.overlay, Some(Overlay::FormDesigner)));
        assert!(tabs.select(&mut active, parked));
        assert_eq!(active.doc.text(), "<!doctype html>\n");
        assert!(tabs.select(&mut active, source));
        assert_eq!(active.doc.text(), "source document");
        assert_eq!(active.range(), 1..6);
        active.history(true);
        assert_eq!(active.doc.text(), "");
    }

    #[test]
    fn never_overwrites_dirty_scratch_or_parks_over_cap() {
        let mut m = Model::new();
        let mut t = Tabs::new();
        m.insert("not saved");
        let id = t.active();
        assert!(t.add(&mut m, Model::new(), true));
        assert_ne!(t.active(), id);
        while t.slots.len() < LIMIT {
            assert!(t.add(&mut m, Model::new(), false));
        }
        assert!(!t.add(&mut m, Model::new(), false));
        assert!(t.select(&mut m, id));
        assert_eq!(m.doc.text(), "not saved");
    }
}
