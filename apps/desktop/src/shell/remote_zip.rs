use super::{format_bytes, hwnd_of, view_model, win32, with_controller, ControllerState};
use crate::{MainWindow, RemoteZipEntryRow};
use slint::{ComponentHandle, Model, ModelRc, VecModel};
use std::{path::Path, rc::Rc, sync::Arc};

pub(super) fn wire_callbacks(main: &MainWindow) {
    main.on_zip_preview_entry_toggled(|index, selected| {
        with_controller(|ctrl| {
            if !ctrl.main.get_zip_preview_extracting() {
                if let Ok(index) = usize::try_from(index) {
                    set_selected(&ctrl.main, index, selected);
                }
            }
        });
    });
    main.on_zip_preview_extract_clicked(|| with_controller(ControllerState::extract_zip_selection));
    main.on_zip_preview_close_clicked(|| {
        with_controller(|ctrl| {
            if let Some(cancel) = &ctrl.zip_extract_cancel {
                cancel.cancel();
                ctrl.main
                    .set_zip_preview_status("Canceling extraction…".into());
            } else {
                ctrl.main.set_zip_preview_open(false);
                ctrl.zip_preview = None;
            }
        });
    });
}

fn set_selected(main: &MainWindow, index: usize, selected: bool) {
    let rows = main.get_zip_preview_entries();
    let Some(mut row) = rows.row_data(index) else {
        return;
    };
    if !row.selectable || row.selected == selected {
        return;
    }
    row.selected = selected;
    rows.set_row_data(index, row);
    main.set_zip_preview_selected_count(
        main.get_zip_preview_selected_count() + if selected { 1 } else { -1 },
    );
}

fn selected_entries(main: &MainWindow) -> Vec<(usize, String)> {
    main.get_zip_preview_entries()
        .iter()
        .enumerate()
        .filter(|(_, row)| row.selectable && row.selected)
        .map(|(index, row)| (index, row.name.to_string()))
        .collect()
}

impl ControllerState {
    pub(super) fn preview_remote_zip(&mut self, source: String) {
        let Some(app) = self.app.clone() else { return };
        if !view_model::is_remote_zip(&source) || self.main.get_zip_preview_extracting() {
            return;
        }
        self.show_main_window();
        self.zip_preview_revision = self.zip_preview_revision.wrapping_add(1);
        let revision = self.zip_preview_revision;
        self.zip_preview = None;
        self.main
            .set_zip_preview_source(view_model::redact_url(&source).into());
        self.main.set_zip_preview_entries(ModelRc::default());
        self.main.set_zip_preview_selected_count(0);
        self.main.set_zip_preview_failed(false);
        self.main
            .set_zip_preview_status("Reading the ZIP directory…".into());
        self.main.set_zip_preview_open(true);
        self.runtime.spawn(async move {
            let result = app.engine.probe_remote_zip(&source).await;
            let _ = slint::invoke_from_event_loop(move || {
                with_controller(|ctrl| {
                    if !ctrl.zip_preview_is_current(revision) {
                        return;
                    }
                    match result {
                        Ok(preview) => {
                            let entries: Vec<_> = preview
                                .entries()
                                .map(|entry| RemoteZipEntryRow {
                                    name: entry.name.as_str().into(),
                                    size: format_bytes(entry.uncompressed_size).into(),
                                    selectable: !entry.name.ends_with('/')
                                        && matches!(entry.method, 0 | 8),
                                    selected: false,
                                })
                                .collect();
                            let status = match entries.len() {
                                0 => "This ZIP archive contains no previewable entries.".to_owned(),
                                1 => "1 entry".to_owned(),
                                count => format!("{count} entries"),
                            };
                            ctrl.main.set_zip_preview_status(status.into());
                            ctrl.main
                                .set_zip_preview_entries(Rc::new(VecModel::from(entries)).into());
                            ctrl.zip_preview = Some(Arc::new(preview));
                        }
                        Err(error) => {
                            ctrl.set_zip_error("Could not preview this ZIP.", &error.to_string())
                        }
                    }
                });
            });
        });
    }

    fn zip_preview_is_current(&self, revision: u64) -> bool {
        self.zip_preview_revision == revision && self.main.get_zip_preview_open()
    }

    fn set_zip_error(&self, prefix: &str, error: &str) {
        self.main.set_zip_preview_failed(true);
        self.main.set_zip_preview_status(
            format!("{prefix} {}", view_model::display_message(error)).into(),
        );
    }

    fn extract_zip_selection(&mut self) {
        let (Some(app), Some(preview)) = (self.app.clone(), self.zip_preview.clone()) else {
            return;
        };
        let selected = selected_entries(&self.main);
        if selected.is_empty() || self.main.get_zip_preview_extracting() {
            return;
        }
        let revision = self.zip_preview_revision;
        let owner = hwnd_of(self.main.window());
        let initial_dir = app.settings().default_download_dir;
        let options = slipstream_engine::RemoteZipExtractOptions::default();
        self.zip_extract_cancel = Some(options.cancel.clone());
        self.main.set_zip_preview_failed(false);
        self.main.set_zip_preview_extracting(true);
        self.runtime.spawn(async move {
            let result = async {
                let picked = tokio::task::spawn_blocking(move || {
                    win32::pick_folder(
                        owner,
                        Some(initial_dir),
                        "Select where to extract the ZIP entries",
                    )
                })
                .await
                .map_err(|error| error.to_string())?;
                let Some(destination) = picked.map_err(|error| error.to_string())? else {
                    return Ok(None);
                };
                let destination = crate::paths::canonical_directory(Path::new(&destination))
                    .map_err(|error| error.to_string())?;
                let names: Vec<_> = selected.iter().map(|(_, name)| name.clone()).collect();
                let mut published = 0;
                let result = app
                    .engine
                    .fetch_remote_zip_entries_with_options(
                        &preview,
                        &names,
                        &destination,
                        &options,
                        |_| published += 1,
                    )
                    .await;
                let extracted = selected
                    .into_iter()
                    .take(published)
                    .map(|(index, _)| index)
                    .collect::<Vec<_>>();
                Ok::<_, String>(Some((extracted, result.err())))
            }
            .await;
            let _ = slint::invoke_from_event_loop(move || {
                with_controller(|ctrl| {
                    if !ctrl.zip_preview_is_current(revision) {
                        return;
                    }
                    ctrl.zip_extract_cancel = None;
                    ctrl.main.set_zip_preview_extracting(false);
                    match result {
                        Ok(Some((extracted, failed))) => {
                            let message = match extracted.len() {
                                1 => "Extracted 1 entry.".to_owned(),
                                count => format!("Extracted {count} entries."),
                            };
                            for index in extracted {
                                set_selected(&ctrl.main, index, false);
                            }
                            if matches!(failed, Some(slipstream_engine::EngineError::Interrupted)) {
                                ctrl.main.set_zip_preview_status(
                                    format!("Extraction canceled. {message}").into(),
                                );
                            } else if let Some(error) = failed {
                                ctrl.set_zip_error(&message, &error.to_string());
                            } else {
                                ctrl.main.set_zip_preview_failed(false);
                                ctrl.main.set_zip_preview_status(message.into());
                            }
                        }
                        Ok(None) => (),
                        Err(error) => ctrl.set_zip_error("Could not start extraction.", &error),
                    }
                });
            });
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zip_selection_ignores_directories_and_keeps_only_pending_entries_for_retry() {
        super::super::tests::use_headless_slint();
        let main = MainWindow::new().unwrap();
        let rows = ["folder/", "folder/done.txt", "pending.txt"]
            .into_iter()
            .map(|name| RemoteZipEntryRow {
                name: name.into(),
                selectable: !name.ends_with('/'),
                ..Default::default()
            })
            .collect::<Vec<_>>();
        main.set_zip_preview_entries(Rc::new(VecModel::from(rows)).into());
        for index in 0..4 {
            set_selected(&main, index, true);
        }
        assert_eq!(main.get_zip_preview_selected_count(), 2);
        assert_eq!(
            selected_entries(&main),
            [(1, "folder/done.txt".into()), (2, "pending.txt".into())]
        );

        set_selected(&main, 1, false);
        assert_eq!(main.get_zip_preview_selected_count(), 1);
        assert_eq!(selected_entries(&main), [(2, "pending.txt".into())]);
    }
}
