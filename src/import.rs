//! Selection and per-file results for the Downloads view.
use crate::download::{ImportCandidate, ImportPreview, ImportReport};
use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;

pub enum ImportState<'a> {
    Ready(&'a ImportPreview),
    Blocked(&'a str),
    Failed(&'a str),
    Imported,
}

pub struct ImportRow {
    pub candidate: ImportCandidate,
    outcome: Option<Result<(), String>>,
    checked: bool,
}

impl ImportRow {
    pub fn state(&self) -> ImportState<'_> {
        match (&self.candidate.preview, &self.outcome) {
            (Err(issue), _) => ImportState::Blocked(issue),
            (Ok(preview), None) => ImportState::Ready(preview),
            (_, Some(Err(error))) => ImportState::Failed(error),
            (_, Some(Ok(()))) => ImportState::Imported,
        }
    }

    fn selectable(&self) -> bool {
        matches!(self.state(), ImportState::Ready(_) | ImportState::Failed(_))
    }

    pub fn checked(&self) -> bool {
        self.selectable() && self.checked
    }
}

#[derive(Default)]
pub struct ImportList {
    pub rows: Vec<ImportRow>,
    pub selected: usize,
    pub detail_page: usize,
    scanned: bool,
}

impl ImportList {
    pub fn replace(&mut self, candidates: Vec<ImportCandidate>) {
        let focused = self.rows.get(self.selected).map(|row| &row.candidate.path);
        let previous: HashMap<_, _> = self
            .rows
            .iter()
            .map(|row| (&row.candidate.path, row))
            .collect();
        let mut selected = None;
        let mut rows = Vec::with_capacity(candidates.len());
        for candidate in candidates {
            if Some(&candidate.path) == focused {
                selected = Some(rows.len());
            }
            // Never silently expand a user's selection on rescan. A changed
            // file at the same path also needs a fresh explicit selection.
            let checked = !self.scanned
                || previous
                    .get(&candidate.path)
                    .is_some_and(|row| row.checked() && row.candidate.preview == candidate.preview);
            rows.push(ImportRow {
                candidate,
                outcome: None,
                checked,
            });
        }
        self.selected = selected.unwrap_or_else(|| self.selected.min(rows.len().saturating_sub(1)));
        self.detail_page = 0;
        self.scanned = true;
        self.rows = rows;
    }

    pub fn move_by(&mut self, delta: isize) {
        self.detail_page = 0;
        self.selected = self
            .selected
            .saturating_add_signed(delta)
            .min(self.rows.len().saturating_sub(1));
    }

    pub fn toggle(&mut self) {
        if let Some(row) = self.rows.get_mut(self.selected) {
            if row.selectable() {
                row.checked = !row.checked;
            }
        }
    }

    pub fn set_all(&mut self, checked: bool) {
        for row in &mut self.rows {
            row.checked = checked && row.selectable();
        }
    }

    pub fn selection(&self) -> Vec<ImportCandidate> {
        self.rows
            .iter()
            .filter(|row| row.checked())
            .map(|row| row.candidate.clone())
            .collect()
    }

    pub fn has_failures(&self) -> bool {
        self.rows
            .iter()
            .any(|row| matches!(row.state(), ImportState::Failed(_)))
    }

    pub fn apply_report(&mut self, report: &ImportReport) {
        let imported: HashSet<_> = report.imported.iter().map(OsStr::new).collect();
        let failures: HashMap<_, _> = report
            .failures
            .iter()
            .map(|f| (&f.path, &f.error))
            .collect();
        let mut first_failure = None;
        for (index, row) in self.rows.iter_mut().enumerate() {
            let path = &row.candidate.path;
            if let Some(error) = failures.get(path) {
                row.outcome = Some(Err(error.to_string()));
                row.checked = true;
                first_failure.get_or_insert(index);
            } else if path.file_name().is_some_and(|name| imported.contains(name)) {
                row.outcome = Some(Ok(()));
                row.checked = false;
            }
        }
        self.detail_page = 0;
        if let Some(index) = first_failure {
            self.selected = index;
        }
    }
}

#[cfg(test)]
impl ImportCandidate {
    pub fn sample(name: &str) -> Self {
        Self {
            path: format!("/downloads/{name}.conf").into(),
            display: format!("{name}.conf (200 bytes, 2 minutes ago)"),
            preview: Ok(ImportPreview {
                endpoint: Some("vpn.example.test:51820".into()),
                address: Some("10.0.0.2/32".into()),
                allowed_ips: Some("0.0.0.0/0, ::/0".into()),
                digest: [1; 32],
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::download::ImportFailure;

    #[test]
    fn rescan_preserves_focus_and_choices_only_for_unchanged_files() {
        let mut list = ImportList::default();
        let same = ImportCandidate::sample("same");
        let skipped = ImportCandidate::sample("skipped");
        let mut changed = ImportCandidate::sample("changed");
        list.replace(vec![same.clone(), skipped.clone(), changed.clone()]);
        assert_eq!(list.selection().len(), 3);
        list.move_by(1);
        list.toggle();
        changed.preview.as_mut().unwrap().digest = [2; 32];
        list.replace(vec![
            ImportCandidate::sample("new"),
            changed,
            same.clone(),
            skipped.clone(),
        ]);
        assert_eq!(list.selected, 3);
        assert_eq!(list.selection(), vec![same]);
        list.replace(vec![skipped]);
        assert_eq!(list.selected, 0);
        assert!(list.selection().is_empty());
        list.replace(Vec::new());
        list.move_by(10);
        list.toggle();
        assert_eq!(list.selected, 0);
        list.replace(vec![ImportCandidate::sample("brand-new")]);
        assert!(list.selection().is_empty());
    }

    #[test]
    fn partial_batch_keeps_only_failed_rows_checked_and_shows_each_reason() {
        let mut list = ImportList::default();
        let mut blocked = ImportCandidate::sample("blocked");
        blocked.preview = Err("invalid".into());
        let first = ImportCandidate::sample("first");
        let last = ImportCandidate::sample("last");
        list.replace(vec![
            blocked,
            ImportCandidate::sample("done"),
            first.clone(),
            last.clone(),
        ]);
        list.toggle();
        assert_eq!(list.selection().len(), 3);
        list.apply_report(&ImportReport {
            imported: vec!["done.conf".into()],
            failures: vec![
                ImportFailure {
                    path: last.path.clone(),
                    error: "changed".into(),
                },
                ImportFailure {
                    path: first.path.clone(),
                    error: "denied".into(),
                },
            ],
        });
        assert_eq!(list.selected, 2);
        assert!(matches!(list.rows[2].state(), ImportState::Failed(e) if e == "denied"));
        assert!(matches!(list.rows[3].state(), ImportState::Failed(e) if e == "changed"));
        assert_eq!(list.selection(), vec![first, last.clone()]);
        list.set_all(false);
        list.set_all(true);
        assert_eq!(list.selection().len(), 2);
        list.apply_report(&ImportReport {
            imported: vec!["first.conf".into()],
            failures: vec![],
        });
        assert_eq!(list.selection(), vec![last]);
        assert!(list.has_failures());
    }
}
