//! Atomic multi-caret and multi-selection edits in one original UTF-8
//! coordinate space. Nothing here depends on a viewport or performs file I/O.
use crate::{check_size, rope::Rope, Document, Error, Revision};
use std::{
    ops::Range,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};

pub const MAX_BATCH_EDITS: usize = 1024;
pub const MAX_BATCH_TEXT_BYTES: usize = 1024 * 1024;
pub const MAX_BATCH_BYTES: usize = 4 * 1024 * 1024;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TextEdit {
    /// Half-open UTF-8 bytes in the original normalized editor snapshot.
    pub range: Range<u64>,
    pub text: String,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BatchConflict {
    DifferentText,
    Overlap,
    Boundary,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BatchResult {
    pub changed: bool,
    /// Post-edit UTF-8 caret for each input edit, in its original input order.
    /// Identical input edits point to the same caret.
    pub carets: Vec<u64>,
    /// Sorted, distinct output positions for the resulting visible cursors.
    pub unique_carets: Vec<u64>,
}

pub struct EditBatchPlan {
    base: Arc<Revision>,
    updated: Option<Revision>,
    weight: u64,
    report: BatchResult,
}
impl EditBatchPlan {
    pub fn report(&self) -> &BatchResult {
        &self.report
    }
    /// Used by rectangle editing after validation: a newly joined grapheme
    /// can cover the lower-level byte caret. Maps against the staged result,
    /// never mutates the live document or changes its history transaction.
    pub(crate) fn map_carets(
        &mut self,
        mut f: impl FnMut(&Revision, u64) -> Result<u64, Error>,
    ) -> Result<(), Error> {
        let r = self.updated.as_ref().unwrap_or(&self.base);
        for at in &mut self.report.carets {
            *at = f(r, *at)?;
        }
        self.report.unique_carets.clone_from(&self.report.carets);
        self.report.unique_carets.sort_unstable();
        self.report.unique_carets.dedup();
        Ok(())
    }
}
fn active(cancel: &AtomicBool) -> Result<(), Error> {
    if cancel.load(Ordering::Relaxed) {
        Err(Error::Cancelled)
    } else {
        Ok(())
    }
}

impl Document {
    /// Prepare a multi-caret or multi-selection transaction without changing
    /// the editor document. An input may be in any order. Exact duplicates
    /// (same original range and raw replacement) are applied once. Different
    /// replacements of the same range, overlapping selections and cursors on
    /// or inside any selection are rejected. Adjacent selections are valid.
    ///
    /// The caps cover all inputs before deduplication. Replacements use the
    /// document's normal LF preference; explicit CR/CRLF and physical bytes
    /// outside the edits are preserved.
    pub fn prepare_edit_batch(
        &self,
        edits: &[TextEdit],
        cancel: &AtomicBool,
    ) -> Result<EditBatchPlan, Error> {
        active(cancel)?;
        if edits.len() > MAX_BATCH_EDITS {
            return Err(Error::Limit("более 1024 правок в одной группе"));
        }
        let mut total = 0;
        for edit in edits {
            active(cancel)?;
            self.validate(&edit.range)?;
            if edit.text.len() > MAX_BATCH_TEXT_BYTES {
                return Err(Error::Limit("одна вставка превышает 1 МиБ"));
            }
            total += edit.text.len();
            if total > MAX_BATCH_BYTES {
                return Err(Error::Limit("суммарный текст правок превышает 4 МиБ"));
            }
        }
        let mut sorted = (0..edits.len()).collect::<Vec<_>>();
        sorted.sort_unstable_by_key(|&i| (edits[i].range.start, edits[i].range.end, i));
        let mut canonical: Vec<usize> = Vec::with_capacity(edits.len());
        let mut alias = vec![0; edits.len()];
        for i in sorted {
            let edit = &edits[i];
            if let Some(&j) = canonical.last() {
                let prev = &edits[j];
                let kind = if prev.range == edit.range {
                    if edit.text == prev.text {
                        alias[i] = canonical.len() - 1;
                        continue;
                    }
                    Some(BatchConflict::DifferentText)
                } else if prev.range.end > edit.range.start {
                    Some(BatchConflict::Overlap)
                } else if prev.range.end == edit.range.start
                    && (prev.range.is_empty() || edit.range.is_empty())
                {
                    Some(BatchConflict::Boundary)
                } else {
                    None
                };
                if let Some(reason) = kind {
                    return Err(Error::ConflictingBatchEdits {
                        first: j,
                        second: i,
                        reason,
                    });
                }
            }
            alias[i] = canonical.len();
            canonical.push(i);
        }

        let encoding = self.current.encoding;
        let bom = self.current.bom;
        let mut plan = EditBatchPlan {
            base: self.current.clone(),
            updated: None,
            weight: 0,
            report: BatchResult {
                changed: false,
                carets: vec![],
                unique_carets: vec![],
            },
        };
        let mut grafts = Vec::with_capacity(canonical.len());
        for i in canonical {
            active(cancel)?;
            let edit = &edits[i];
            encoding.check(&edit.text)?;
            let (added, _) = Rope::parse(&edit.text, Some(self.current.eol));
            if self.current.rope.same_layout(edit.range.clone(), &added)? {
                // A no-op only projects the caret at the end of its old
                // interval; leave the actual unchanged subtree in place.
                grafts.push((edit.range.end..edit.range.end, Rope::default()));
            } else {
                plan.report.changed = true;
                plan.weight += edit.range.end - edit.range.start + added.len() + 8192;
                grafts.push((edit.range.clone(), added));
            }
        }
        let mut carets = Vec::with_capacity(grafts.len());
        if plan.report.changed {
            let output = self.current.rope.splice_ordered(
                grafts.iter().map(|(r, v)| (r.clone(), v)),
                |r| {
                    active(cancel)?;
                    check_size(r.external_len(encoding, bom))?;
                    carets.push(r.len());
                    Ok(())
                },
            )?;
            check_size(output.external_len(encoding, bom))?;
            plan.weight = plan.weight.min(self.len_bytes() + output.len() + 8192);
            plan.updated = Some(Revision {
                rope: output,
                ..(*self.current).clone()
            });
        } else {
            carets.extend(grafts.iter().map(|(r, _)| r.end));
        }
        plan.report.carets = alias.into_iter().map(|i| carets[i]).collect();
        carets.dedup();
        plan.report.unique_carets = carets;
        active(cancel)?;
        Ok(plan)
    }

    /// Commit once, without adopting a cloned path, save marker or history.
    /// A result prepared against a different live revision is never applied.
    pub fn apply_edit_batch(&mut self, plan: EditBatchPlan) -> Result<BatchResult, Error> {
        if !Arc::ptr_eq(&self.current, &plan.base) {
            return Err(Error::StaleEdit);
        }
        if let Some(rev) = plan.updated {
            self.commit(rev, plan.weight);
        }
        Ok(plan.report)
    }

    pub fn edit_batch(
        &mut self,
        edits: &[TextEdit],
        cancel: &AtomicBool,
    ) -> Result<BatchResult, Error> {
        let plan = self.prepare_edit_batch(edits, cancel)?;
        active(cancel)?;
        self.apply_edit_batch(plan)
    }
}
