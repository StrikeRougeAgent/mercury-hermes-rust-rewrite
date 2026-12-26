//! Settings > Backup, adapted from stock 0284ce17 backup-settings.tsx.
//! Native snapshots have an explicit, narrower scope than stock whole-home
//! backups and Cloud transfer. No cloud login or service request is made here.
use crate::i18n::tr;
use crate::{Mercury, Message, appearance::text, ui};
use mercury_library::{
    Library, NativeBackupSummary, NativeRestoreReport, NativeRestoreRequest, NativeRestoreTarget,
};
use iced::{
    Alignment, Element, Fill, Font, Padding, Task,
    widget::{Space, button, column, container, row, scrollable, text_input},
};
use std::{fmt, path::PathBuf, sync::Arc};

mod storage;
#[cfg(test)]
mod restore_tests;

#[derive(Clone)]
pub(super) enum Action {
    MeasureStorage,
    StorageMeasured(storage::Reading),
    ExportPath(String),
    SourcePath(String),
    BrowseExport,
    BrowseSource,
    ExportChosen(Result<Option<PathBuf>, String>),
    SourceChosen(Result<Option<PathBuf>, String>),
    Export,
    Exported(Result<NativeBackupSummary, String>),
    Inspect,
    Inspected(Arc<NativeRestoreTarget>, Result<Arc<NativeRestoreRequest>, String>),
    Import,
    Imported(Arc<NativeRestoreTarget>, Result<NativeRestoreReport, String>),
}
impl fmt::Debug for Action {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::MeasureStorage => "MeasureStorage",
            Self::StorageMeasured(_) => "StorageMeasured",
            Self::ExportPath(_) => "BackupDestination",
            Self::SourcePath(_) => "BackupSource",
            Self::BrowseExport => "ChooseBackupDestination",
            Self::BrowseSource => "ChooseBackupSource",
            Self::ExportChosen(_) => "BackupDestinationChosen",
            Self::SourceChosen(_) => "BackupSourceChosen",
            Self::Export => "ExportNativeBackup",
            Self::Exported(_) => "NativeBackupExported",
            Self::Inspect => "InspectNativeBackup",
            Self::Inspected(..) => "NativeBackupInspected",
            Self::Import => "ImportNativeBackup",
            Self::Imported(..) => "NativeBackupImported",
        })
    }
}

#[derive(Default)]
pub(super) struct State {
    storage: storage::State,
    export_path: String,
    source_path: String,
    busy: bool,
    operation: &'static str,
    request: Option<Arc<NativeRestoreTarget>>,
    plan: Option<Arc<NativeRestoreRequest>>,
    error: Option<String>,
    result: Option<String>,
}
impl State {
    pub(super) fn update(
        &mut self,
        action: Action,
        library: Option<Library>,
        running: bool,
    ) -> Task<Action> {
        if !self.accept_reply(&action, library.as_ref()) {
            return Task::none();
        }
        match action {
            Action::MeasureStorage if !self.busy => return self.storage.measure(library),
            Action::StorageMeasured(reading) => self.storage.accept(reading, library.as_ref()),
            Action::ExportPath(path) if !self.busy => {
                self.export_path = path;
                self.error = None;
            }
            Action::SourcePath(path) if !self.busy => {
                self.source_path = path;
                self.plan = None;
                self.error = None;
            }
            Action::BrowseExport if !self.busy => {
                return Task::perform(
                    async {
                        tokio::task::spawn_blocking(|| {
                            let date = cfg!(target_os = "macos").then(|| chrono::Utc::now().date_naive());
                            let (title, name) = backup_destination(date);
                            crate::picker::save(title, &name)
                        })
                            .await
                            .map_err(|_| tr("Could not open the backup save panel").to_owned())
                            .and_then(|result| result)
                    },
                    Action::ExportChosen,
                );
            }
            Action::BrowseSource if !self.busy => {
                return Task::perform(
                    async {
                        tokio::task::spawn_blocking(|| crate::picker::choose(tr("Select a native Mercury backup to inspect"), false))
                            .await
                            .map_err(|_| tr("Could not open the backup file picker").to_owned())
                            .and_then(|result| result)
                    },
                    Action::SourceChosen,
                );
            }
            Action::ExportChosen(result) => match result {
                Ok(Some(path)) => match path.to_str() {
                    Some(path) => self.export_path = path.into(),
                    None => self.error = Some(tr("Choose a path with a UTF-8 filename").into()),
                },
                Ok(None) => {}
                Err(error) => self.error = Some(error),
            },
            Action::SourceChosen(result) => match result {
                Ok(Some(path)) => match path.to_str() {
                    Some(path) => {
                        self.source_path = path.into();
                        self.plan = None;
                    }
                    None => self.error = Some(tr("Choose a path with a UTF-8 filename").into()),
                },
                Ok(None) => {}
                Err(error) => self.error = Some(error),
            },
            Action::Export if !self.busy => {
                if running {
                    self.error=Some(tr("Stop the current response and scheduled runs before making a native backup.").into());
                    return Task::none();
                }
                if self.export_path.trim().is_empty() {
                    return self.update(Action::BrowseExport, library, running);
                }
                let Some(library) = library else {
                    self.error = Some(tr("Native profile is unavailable").into());
                    return Task::none();
                };
                let path = PathBuf::from(self.export_path.trim());
                self.begin("Backing up…");
                return Task::perform(
                    async move {
                        tokio::task::spawn_blocking(move || {
                            library
                                .export_native_backup(&path)
                                .map_err(|error| format!("{error:#}"))
                        })
                        .await
                        .map_err(|_| tr("The backup did not finish").to_owned())
                        .and_then(|result| result)
                    },
                    Action::Exported,
                );
            }
            Action::Exported(result) => {
                self.busy = false;
                match result {
                    Ok(summary) => {
                        self.result = Some(crate::tr_format!(
                            "Saved {} conversations and {} files to {}.", "已将 {} 条对话和 {} 个文件保存到 {}。", "已將 {} 條對話和 {} 個檔案儲存到 {}。",
                            summary.sessions, summary.files, self.export_path
                        ))
                    }
                    Err(error) => self.error = Some(error),
                }
            }
            Action::Inspect if !self.busy => return self.inspect(library, running),
            Action::Inspected(_, result) => match result {
                Ok(plan) => self.plan = Some(plan),
                Err(error) => self.error = Some(error),
            },
            Action::Import if !self.busy => return self.import(library, running),
            Action::Imported(_, result) => {
                match result {
                    Ok(report) => {
                        self.storage = storage::State::default();
                        self.plan = None;
                        self.result = Some(crate::tr_format!(
                            "Imported {} conversations as new copies. Recovery files: {}. Your current chat and workspace selection were retained.", "已将 {} 条对话作为新副本导入。恢复文件位于 {}。当前聊天和工作区选择均已保留。", "已將 {} 條對話作為新複本匯入。還原檔案位於 {}。目前聊天和工作區選取均已保留。",
                            report.sessions,
                            report.recovery_directory.display()
                        ));
                    }
                    Err(error) => self.error = Some(error),
                }
            }
            _ => {}
        }
        Task::none()
    }

    fn start(&mut self, library: &Library, operation: &'static str) -> Option<Arc<NativeRestoreTarget>> {
        let Ok(target) = NativeRestoreTarget::capture(library) else {
            self.plan = None;
            self.result = None;
            self.error = Some(tr("Native profile is unavailable").into());
            return None;
        };
        self.begin(operation);
        let request = Arc::new(target);
        self.request = Some(request.clone());
        Some(request)
    }

    fn matches_request(&self, request: &Arc<NativeRestoreTarget>, library: Option<&Library>) -> bool {
        self.request.as_ref().is_some_and(|active| Arc::ptr_eq(active, request))
            && library.is_some_and(|current| request.matches(current))
    }

    pub(super) fn imported(&self, action: &Action, library: Option<&Library>) -> bool {
        matches!(action, Action::Imported(request, Ok(_)) if self.matches_request(request, library))
    }

    fn accept_reply(&mut self, action: &Action, library: Option<&Library>) -> bool {
        let (Action::Inspected(request, _) | Action::Imported(request, _)) = action else {
            return true;
        };
        let accept = self.matches_request(request, library);
        if self.request.as_ref().is_some_and(|active| Arc::ptr_eq(active, request)) {
            self.request = None;
            self.busy = false;
            if !accept {
                self.plan = None;
            }
        }
        accept
    }

    fn inspect(&mut self, library: Option<Library>, running: bool) -> Task<Action> {
        if self.source_path.trim().is_empty() {
            return self.update(Action::BrowseSource, library, running);
        }
        self.plan = None;
        let Some(library) = library else {
            self.error = Some(tr("Native profile is unavailable").into());
            return Task::none();
        };
        let path = PathBuf::from(self.source_path.trim());
        let Some(request) = self.start(&library, "Inspecting backup…") else { return Task::none() };
        Task::perform(
            async move {
                tokio::task::spawn_blocking(move || {
                    library.review_native_backup(&path)
                        .map(Arc::new)
                        .map_err(|error| format!("{error:#}"))
                })
                .await
                .map_err(|_| tr("Could not inspect native backup").to_owned())
                .and_then(|result| result)
            },
            move |result| Action::Inspected(request.clone(), result),
        )
    }

    fn import(&mut self, library: Option<Library>, running: bool) -> Task<Action> {
        if running {
            self.error = Some(
                tr("Stop the current response and scheduled runs before importing a backup.").into(),
            );
            return Task::none();
        }
        let Some((library, plan)) = library.zip(self.plan.clone())
            .filter(|(library, plan)| plan.is_for(library))
        else {
            self.plan = None;
            self.error = Some(tr("Inspect a native backup first").into());
            return Task::none();
        };
        let Some(request) = self.start(&library, "Importing backup…") else { return Task::none() };
        Task::perform(
            async move {
                tokio::task::spawn_blocking(move || {
                    library.restore_native_backup(&plan).map_err(|error| format!("{error:#}"))
                })
                .await
                .map_err(|_| tr("Could not import native backup").to_owned())
                .and_then(|result| result)
            },
            move |result| Action::Imported(request.clone(), result),
        )
    }

    fn begin(&mut self, operation: &'static str) {
        self.busy = true;
        self.operation = operation;
        self.result = None;
        self.error = None;
    }
}

fn memory_preview(request: &NativeRestoreRequest) -> String {
    let files = request.memory_recovery_files();
    if files.is_empty() {
        return tr("No memory or persona files in this backup.").into();
    }
    crate::tr_format!(
        "Available for manual recovery — {}",
        "可手动恢复的文件 — {}",
        "可手動復原的檔案 — {}",
        files.join(", ")
    )
}

pub(super) fn view(app: &Mercury) -> Element<'_, Message> {
    let state = &app.backup;
    let p = ui::palette(app.dark);
    let running = app.running;
    let mut content=column![
        heading("archive",tr("Back up this agent"),app.dark),
        row![text(tr("Save the native profile to one private file. Includes conversations, attachment snapshots, imported-history copies, saved drafts, project metadata, and recovery copies of native settings, memory and schedules.")).size(12).color(p.muted).width(Fill),
            button(text(if state.busy&&state.operation=="Backing up…"{tr("Backing up…")}else{tr("Back up")}).size(12)).on_press_maybe((!state.busy&&!running).then_some(Message::Backup(Action::Export))).padding([7,12]).style(button::secondary)
        ].spacing(16).align_y(Alignment::Start),
        text(tr("Destination")).size(12),
        row![text_input(tr("Choose a new .mercury-native.json file"),&state.export_path).on_input(|path|Message::Backup(Action::ExportPath(path))).padding(8).size(12),
            button(text(tr("Browse…")).size(12)).on_press_maybe((!state.busy).then_some(Message::Backup(Action::BrowseExport))).padding([7,10]).style(button::secondary)
        ].spacing(8),
        text(tr("Saved provider keys, Nous logins, Telegram credentials/inbox and workspace files are excluded. Conversation and recovery content can contain private information; the archive is not encrypted. Existing destination files are retained.")).size(12).color(p.muted),
        Space::new().height(14),
        heading("folder-opened",tr("Import a native backup"),app.dark),
        text(tr("Inspect the file, then add conversations as new copies. Existing sessions, credentials and settings stay in place. Imported conversations use new empty workspaces; reselect a project manually when needed. Settings, memory, schedule definitions and queued prompts are kept as recovery files and never activated.")).size(12).color(p.muted),
        row![text_input(tr("Select a native backup (.json)"),&state.source_path).on_input(|path|Message::Backup(Action::SourcePath(path))).padding(8).size(12),
            button(text(tr("Browse…")).size(12)).on_press_maybe((!state.busy).then_some(Message::Backup(Action::BrowseSource))).padding([7,10]).style(button::secondary),
            button(text(tr("Inspect")).size(12)).on_press_maybe((!state.busy).then_some(Message::Backup(Action::Inspect))).padding([7,10]).style(button::secondary)
        ].spacing(8),
    ].spacing(12);
    if let Some(plan) = state.plan.as_ref().filter(|plan| app.library.as_ref().is_some_and(|library| plan.is_for(library))) {
        let summary = plan.summary();
        content = content.push(
            row![
                column![
                    text(crate::tr_format!(
                        "{} conversations · {} files · {:.1} MiB", "{} 条对话 · {} 个文件 · {:.1} MiB", "{} 條對話 · {} 個檔案 · {:.1} MiB",
                        summary.sessions,
                        summary.files,
                        summary.content_bytes as f64 / (1024.0 * 1024.0)
                    ))
                    .size(13)
                    .font(semibold()),
                    text(crate::tr_format!(
                        "Created {} · {} project references", "创建于 {} · 引用了 {} 个项目", "建立於 {} · 參照了 {} 個專案",
                        summary.created_at, summary.projects
                    ))
                    .size(12)
                    .color(p.muted),
                    text(memory_preview(plan)).size(12),
                    text(tr("Reliquary records, shared project grants, approved identity, external and plugin memory stores and their sign-ins stay with the original profile."))
                        .size(12)
                        .color(p.muted)
                ]
                .spacing(4)
                .width(Fill),
                button(text(tr("Import copies")).size(12))
                    .on_press_maybe(
                        (!state.busy && !running).then_some(Message::Backup(Action::Import))
                    )
                    .padding([7, 12])
            ]
            .spacing(16)
            .align_y(Alignment::Center),
        );
    }
    if state.busy {
        content = content.push(text(tr(state.operation)).size(12).color(p.muted));
    }
    if let Some(error) = &state.error {
        content = content.push(
            text(error)
                .size(12)
                .color(iced::Color::from_rgb8(190, 70, 70)),
        );
    }
    if let Some(result) = &state.result {
        content = content.push(text(result).size(12).color(p.muted));
    }
    content=content.push(Space::new().height(12)).push(text(tr("Native archive v1 (.mercury-native.json). This covers the files listed above; it is distinct from the upstream whole-profile backup and Hermes Cloud transfer formats.")).size(11).color(p.muted));
    content = content.push(Space::new().height(12)).push(
        state.storage.view(app.library.as_ref(), app.dark, state.busy)
    );
    scrollable(
        container(content)
            .padding(Padding {
                top: 4.0,
                right: 32.0,
                bottom: 80.0,
                left: 32.0,
            })
            .width(Fill),
    )
    .height(Fill)
    .into()
}
fn heading<'a>(icon: &'static str, label: &'a str, dark: bool) -> Element<'a, Message> {
    let p = ui::palette(dark);
    row![
        ui::icon(icon, 16, p.muted),
        text(label).size(14).font(semibold())
    ]
    .spacing(8)
    .align_y(Alignment::Center)
    .into()
}
fn semibold() -> Font {
    Font {
        weight: iced::font::Weight::Semibold,
        ..crate::appearance::font()
    }
}

fn backup_destination(date: Option<chrono::NaiveDate>) -> (&'static str, String) {
    match date {
        Some(date) => (tr("Save a native Mercury profile backup to a new file"), format!("mercury-{date}.mercury-native.json")),
        None => (tr("Back up Mercury"), "Mercury.mercury-native.json".into()),
    }
}

#[test]
fn backup_dialog_preserves_the_native_extension_and_mac_date() {
    let date = chrono::NaiveDate::from_ymd_opt(2026, 1, 4).unwrap();
    assert_eq!(backup_destination(Some(date)).1, "mercury-2026-01-04.mercury-native.json");
    assert_eq!(backup_destination(None).1, "Mercury.mercury-native.json");
}
