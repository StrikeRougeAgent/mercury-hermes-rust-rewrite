//! Files the user chose in the composer. Drafts belong to a single native chat.
use hermes_engine::Attachment;
use iced::widget::{button, column, row, text};
use iced::{Alignment, Element};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
};
use tempfile::NamedTempFile;

#[derive(Clone)]
pub(super) enum Action {
    Choose,
    Selected(String, u64, Result<Option<PathBuf>, String>),
    Drop(PathBuf),
    /// A clipboard image: `Drop` plus removing the temporary copy the paste wrote.
    Pasted(PathBuf),
    Captured(String, u64, Result<Attachment, String>),
    Remove(usize),
}
impl std::fmt::Debug for Action {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Attachment action")
    }
}

#[derive(Default)]
pub(super) struct DraftFiles {
    pub(super) files: Vec<Attachment>,
    pub(super) pending: usize,
    /// Prevent a picker or drop from starting a capture before the archive reply arrives.
    pub(super) archive_pending: Option<(String, u64)>,
    /// A file picker open for this chat. Archiving waits for it, so its choice is never dropped.
    pub(super) picking: Option<(String, u64)>,
}

/// Whether `slot` belongs to this chat in this run (a reopened chat starts a new run).
fn held_for(slot: &Option<(String, u64)>, owner: &str, epoch: u64) -> bool {
    slot.as_ref().is_some_and(|(id, original_epoch)| id == owner && *original_epoch == epoch)
}

impl DraftFiles {
    pub(super) fn load(directory: &Path) -> Result<Self, String> {
        let bytes = match fs::read(directory.join("draft-attachments.json")) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(e.to_string()),
        };
        if bytes.len() > 128 * 1024 {
            return Err("Invalid attachment draft".into());
        }
        let files: Vec<Attachment> = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
        Attachment::validate_set(&files).map_err(|e| e.to_string())?;
        Ok(Self { files, ..Self::default() })
    }
    pub(super) fn picking(&self, owner: &str, epoch: u64) -> bool { held_for(&self.picking, owner, epoch) }
    pub(super) fn archiving(&self, owner: &str, epoch: u64) -> bool { held_for(&self.archive_pending, owner, epoch) }
    pub(super) fn replace(&mut self, dir: &Path, files: Vec<Attachment>) -> Result<(), String> {
        Attachment::validate_set(&files).map_err(|e| e.to_string())?;
        let mut temp = NamedTempFile::new_in(dir).map_err(|e| e.to_string())?;
        serde_json::to_writer(&mut temp, &files).map_err(|e| e.to_string())?;
        temp.flush()
            .and_then(|_| temp.as_file().sync_all())
            .map_err(|e| e.to_string())?;
        temp.persist(dir.join("draft-attachments.json"))
            .map_err(|e| e.to_string())?;
        self.files = files;
        Ok(())
    }
    pub(super) fn view(&self) -> Element<'_, Action> {
        let mut list = column![].spacing(2);
        for (index, file) in self.files.iter().enumerate() {
            list = list.push(
                row![
                    text(&file.name).size(12),
                    button(text("×").size(13))
                        .padding([1, 5])
                        .on_press(Action::Remove(index))
                        .style(button::text)
                ]
                .spacing(4)
                .align_y(Alignment::Center),
            );
        }
        if self.pending > 0 {
            list = list.push(text("Adding attachment…").size(11));
        }
        list.into()
    }
}

/// The clipboard's image, written to a PNG the attachment pipeline captures like a picked file.
/// `Ok(None)` when the clipboard holds no image (the composer then pastes its text).
///
/// An unusable clipboard (no display, a Wayland session without the data-control protocol) answers
/// `Ok(None)` too, on purpose: Ctrl+V must not raise a banner where the text editor's own paste is
/// still the right answer, and the editor pastes text without this function.
#[cfg_attr(test, mutants::skip)]
pub(super) fn clipboard_image() -> Result<Option<PathBuf>, String> {
    let Ok(mut clipboard) = arboard::Clipboard::new() else { return Ok(None) };
    let Ok(image) = clipboard.get_image() else { return Ok(None) };
    let buffer = image::RgbaImage::from_raw(image.width as u32, image.height as u32, image.bytes.into_owned())
        .ok_or("The clipboard image is malformed")?;
    let path = std::env::temp_dir().join(format!("hermes-paste-{}.png", uuid::Uuid::new_v4()));
    write_private_png(&buffer, &path)?;
    Ok(Some(path))
}

/// The clipboard image goes to the system temporary directory, which a shared `/tmp` lets other
/// local users list; a UUID hides the name from guessing but not from a listing, so the file itself
/// is created owner-only. On Windows the per-user temporary directory is already private.
fn write_private_png(buffer: &image::RgbaImage, path: &std::path::Path) -> Result<(), String> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(path).map_err(|error| format!("Could not save the pasted image: {error}"))?;
    let mut writer = std::io::BufWriter::new(file);
    buffer.write_to(&mut writer, image::ImageFormat::Png)
        .map_err(|error| format!("Could not save the pasted image: {error}"))
}

pub(super) fn choose() -> Result<Option<PathBuf>, String> {
    crate::picker::choose("Attach a file",false)
}

impl super::Hermes {
    pub(super) fn attachment_action(&mut self, action: Action) -> iced::Task<super::Message> {
        use super::Message;
        use iced::Task;
        let Some(chat) = self.current.as_ref() else {
            return Task::none();
        };
        let id = chat.id.clone();
        let directory = chat.directory.clone();
        let epoch = self.run_id;
        if matches!(action, Action::Choose | Action::Drop(_) | Action::Pasted(_))
            && self.draft_files.archiving(&id, epoch)
        {
            // A paste's copy is ours to remove: nothing will capture it now.
            if let Action::Pasted(path) = &action { let _ = std::fs::remove_file(path); }
            self.note("Wait for this chat to finish archiving before adding an attachment.");
            return Task::none();
        }
        match action {
            Action::Choose => {
                self.attach_menu = false;
                // One picker at a time: a second would replace the marker that holds archiving.
                if self.draft_files.picking(&id, epoch) { return Task::none(); }
                self.draft_files.picking = Some((id.clone(), epoch));
                return Task::perform(
                    async {
                        tokio::task::spawn_blocking(choose)
                            .await
                            .map_err(|e| e.to_string())
                            .and_then(|r| r)
                    },
                    move |result| Message::Attachment(Action::Selected(id.clone(), epoch, result)),
                );
            }
            Action::Selected(owner, original_epoch, result) => {
                if owner != id || original_epoch != epoch {
                    return Task::none();
                }
                self.draft_files.picking = None;
                match result {
                    Ok(Some(path)) => return self.attachment_action(Action::Drop(path)),
                    Err(e) => self.error(e),
                    Ok(None) => {}
                }
            }
            Action::Drop(path) => {
                if self.screen != super::Screen::Chat {
                    return Task::none();
                }
                if self.draft_files.files.len() + self.draft_files.pending >= 8 {
                    self.error("Attach up to eight files per message");
                    return Task::none();
                }
                self.draft_files.pending += 1;
                return Task::perform(
                    async move {
                        tokio::task::spawn_blocking(move || {
                            Attachment::capture(&directory, &path).map_err(|e| format!("{e:#}"))
                        })
                        .await
                        .map_err(|e| e.to_string())
                        .and_then(|r| r)
                    },
                    move |result| Message::Attachment(Action::Captured(id.clone(), epoch, result)),
                );
            }
            Action::Pasted(path) => {
                if self.screen != super::Screen::Chat {
                    let _ = std::fs::remove_file(path);
                    return Task::none();
                }
                if self.draft_files.files.len() + self.draft_files.pending >= 8 {
                    let _ = std::fs::remove_file(path);
                    self.error("Attach up to eight files per message");
                    return Task::none();
                }
                self.draft_files.pending += 1;
                return Task::perform(
                    async move {
                        tokio::task::spawn_blocking(move || {
                            let captured = Attachment::capture(&directory, &path).map_err(|e| format!("{e:#}"));
                            let _ = std::fs::remove_file(&path);
                            captured
                        })
                        .await
                        .map_err(|e| e.to_string())
                        .and_then(|r| r)
                    },
                    move |result| Message::Attachment(Action::Captured(id.clone(), epoch, result)),
                );
            }
            Action::Captured(owner, original_epoch, result) => {
                if owner != id || original_epoch != epoch {
                    return Task::none();
                }
                self.draft_files.pending = self.draft_files.pending.saturating_sub(1);
                match result {
                    Ok(file) => {
                        let mut files = self.draft_files.files.clone();
                        if !files.contains(&file) {
                            files.push(file);
                            if let Err(e) = self.draft_files.replace(&directory, files) {
                                self.error(e);
                            }
                        }
                    }
                    Err(e) => self.error(e),
                }
            }
            Action::Remove(index) => {
                if index < self.draft_files.files.len() {
                    let mut files = self.draft_files.files.clone();
                    files.remove(index);
                    if let Err(e) = self.draft_files.replace(&directory, files) {
                        self.error(e);
                    }
                }
            }
        }
        Task::none()
    }
}
pub(super) fn drop_event(
    event: iced::Event,
    _status: iced::event::Status,
    _window: iced::window::Id,
) -> Option<super::Message> {
    if let iced::Event::Window(iced::window::Event::FileDropped(path)) = event {
        Some(super::Message::Attachment(Action::Drop(path)))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Hermes, Message};
    use iced::widget::text_editor;
    use serde_json::json;

    fn open_chat(app: &mut Hermes, title: &str) -> hermes_library::SessionSummary {
        let summary = app.library.as_ref().unwrap().create_session(None, Some(title)).unwrap();
        app.open_gateway_chat(summary.clone());
        app.chat.ready = true;
        app.chat.tasks.clear();
        summary
    }

    #[test]
    fn archiving_the_current_chat_waits_for_its_loading_attachment() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = Hermes::new();
            let chat = open_chat(&mut app, "Attachment draft");
            let epoch = app.run_id;
            let source = tempfile::tempdir().unwrap();
            let path = source.path().join("note.txt");
            fs::write(&path, "Keep this draft attachment").unwrap();
            app.composer = text_editor::Content::with_text("Read this note");
            let capture = app.attachment_action(Action::Drop(path.clone()));
            assert!(iced_runtime::task::into_stream(capture).is_some());
            assert_eq!(app.draft_files.pending, 1);

            let archive = app.update_inner(Message::ArchiveSession(chat.id.clone(), true));
            assert!(iced_runtime::task::into_stream(archive).is_none(), "no archive request can leave its capture behind");
            assert_eq!(app.current.as_ref().unwrap().id, chat.id);
            assert!(!app.library.as_ref().unwrap().session(&chat.id).unwrap().archived);

            let file = Attachment::capture(&chat.directory, &path).unwrap();
            let _ = app.attachment_action(Action::Captured(chat.id.clone(), epoch, Ok(file.clone())));
            assert_eq!(app.draft_files.pending, 0);
            assert_eq!(DraftFiles::load(&chat.directory).unwrap().files, vec![file.clone()]);

            let archive = app.update_inner(Message::ArchiveSession(chat.id.clone(), true));
            assert!(iced_runtime::task::into_stream(archive).is_some());
            app.library.as_ref().unwrap().set_archived(&chat.id, true).unwrap();
            let _ = app.update_inner(Message::CatalogSessionChanged(epoch, chat.id.clone(), true, Ok(json!({}))));
            assert!(app.current.as_ref().is_none_or(|current| current.id != chat.id));
            assert_eq!(app.draft_files.pending, 0);
            assert!(app.draft_files.files.is_empty());
            assert_eq!(DraftFiles::load(&chat.directory).unwrap().files, vec![file]);
            assert_eq!(fs::read_to_string(chat.directory.join("draft.txt")).unwrap(), "Read this note");

            let next = open_chat(&mut app, "Next chat");
            assert_eq!(app.current.as_ref().unwrap().id, next.id, "the finished capture cannot stall the next chat");
        });
    }

    #[test]
    fn a_pasted_image_counts_while_it_loads() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = Hermes::new();
            let _chat = open_chat(&mut app, "Paste counts");
            let source = tempfile::tempdir().unwrap();
            let path = source.path().join("paste.png");
            fs::write(&path, b"png").unwrap();

            let out = app.attachment_action(Action::Pasted(path.clone()));
            assert!(iced_runtime::task::into_stream(out).is_some(), "a paste in the chat starts a capture");
            assert_eq!(app.draft_files.pending, 1, "the capture is counted while it loads");
        });
    }

    #[test]
    fn a_paste_counts_the_attachments_already_waiting_against_the_limit() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = Hermes::new();
            let _chat = open_chat(&mut app, "Paste at the limit");
            let source = tempfile::tempdir().unwrap();
            let note = source.path().join("note.txt");
            fs::write(&note, "note").unwrap();
            // Eight files waiting fill the message on their own.
            let waiting = Attachment::capture(&app.current.as_ref().unwrap().directory, &note)
                .expect("a text file staged into the chat's folder");
            app.draft_files.files = vec![waiting; 8];
            app.draft_files.pending = 1;
            let paste = source.path().join("paste.png");
            fs::write(&paste, b"png").unwrap();

            let out = app.attachment_action(Action::Pasted(paste.clone()));
            assert!(iced_runtime::task::into_stream(out).is_none(), "a full message takes no more files");
            assert!(!paste.exists(), "and the paste's copy is removed");
            assert_eq!(app.draft_files.pending, 1, "nothing new is counted");

            // Eight waiting files and nothing in flight fill the message on their own, too.
            app.draft_files.pending = 0;
            let second = source.path().join("second.png");
            fs::write(&second, b"png").unwrap();
            let out = app.attachment_action(Action::Pasted(second.clone()));
            assert!(iced_runtime::task::into_stream(out).is_none(), "eight waiting files are a full message");
            assert_eq!(app.draft_files.pending, 0, "and the paste is not counted");
            assert!(!second.exists(), "its copy is removed");
            let more = source.path().join("more.txt");
            fs::write(&more, "more").unwrap();
            let out = app.attachment_action(Action::Drop(more.clone()));
            assert!(iced_runtime::task::into_stream(out).is_none(), "eight waiting files are a full message");
            assert_eq!(app.draft_files.files.len(), 8, "and nothing is added");
        });
    }

    #[test]
    fn a_pasted_image_is_written_owner_only_and_never_over_another_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("paste.png");
        let buffer = image::RgbaImage::from_pixel(1, 1, image::Rgba([1, 2, 3, 4]));
        write_private_png(&buffer, &path).unwrap();

        let written = fs::read(&path).unwrap();
        assert!(written.starts_with(&[0x89, b'P', b'N', b'G']), "a PNG is written, not a placeholder");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "a shared temporary directory lists the name, so only the owner may read it");
        }
        assert!(write_private_png(&buffer, &path).is_err(), "an existing file is never overwritten");
    }

    #[test]
    fn a_paste_outside_the_chat_screen_is_dropped_with_its_copy() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = Hermes::new();
            let _chat = open_chat(&mut app, "Paste elsewhere");
            app.screen = crate::Screen::Workspaces;
            let source = tempfile::tempdir().unwrap();
            let path = source.path().join("paste.png");
            fs::write(&path, b"png").unwrap();

            let out = app.attachment_action(Action::Pasted(path.clone()));
            assert!(iced_runtime::task::into_stream(out).is_none(), "an attachment belongs to the chat screen");
            assert!(!path.exists(), "and its copy is removed");
            assert_eq!(app.draft_files.pending, 0);
        });
    }

    #[test]
    fn a_paste_while_archiving_is_dropped_and_its_copy_removed() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = Hermes::new();
            let chat = open_chat(&mut app, "Paste while archiving");
            app.draft_files.archive_pending = Some((chat.id.clone(), app.run_id));
            let source = tempfile::tempdir().unwrap();
            let path = source.path().join("paste.png");
            fs::write(&path, b"png").unwrap();

            let out = app.attachment_action(Action::Pasted(path.clone()));
            assert!(iced_runtime::task::into_stream(out).is_none(), "no capture starts while the chat archives");
            assert!(!path.exists(), "the paste's copy is removed");
            assert_eq!(app.draft_files.pending, 0);
        });
    }

    #[test]
    fn an_open_picker_holds_archiving_so_its_choice_stays_attached() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = Hermes::new();
            let chat = open_chat(&mut app, "Picker open");
            let epoch = app.run_id;
            let source = tempfile::tempdir().unwrap();
            let path = source.path().join("note.txt");
            fs::write(&path, "Chosen while Archive was pressed").unwrap();
            let picker = app.attachment_action(Action::Choose);
            assert!(iced_runtime::task::into_stream(picker).is_some());

            let archive = app.update_inner(Message::ArchiveSession(chat.id.clone(), true));
            assert!(iced_runtime::task::into_stream(archive).is_none(), "archiving waits for the open picker");
            assert_eq!(app.current.as_ref().unwrap().id, chat.id);
            assert!(!app.library.as_ref().unwrap().session(&chat.id).unwrap().archived);

            let capture = app.attachment_action(Action::Selected(chat.id.clone(), epoch, Ok(Some(path.clone()))));
            assert!(iced_runtime::task::into_stream(capture).is_some(), "the first choice is captured without picking again");
            let file = Attachment::capture(&chat.directory, &path).unwrap();
            let _ = app.attachment_action(Action::Captured(chat.id.clone(), epoch, Ok(file.clone())));
            assert_eq!(DraftFiles::load(&chat.directory).unwrap().files, vec![file]);

            let archive = app.update_inner(Message::ArchiveSession(chat.id.clone(), true));
            assert!(iced_runtime::task::into_stream(archive).is_some(), "a closed picker no longer holds archiving");
        });
    }

    #[test]
    fn a_second_choose_while_the_picker_is_open_is_ignored() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = Hermes::new();
            let chat = open_chat(&mut app, "Picker twice");
            let epoch = app.run_id;
            let source = tempfile::tempdir().unwrap();
            let path = source.path().join("note.txt");
            fs::write(&path, "Chosen in the first picker").unwrap();
            assert!(iced_runtime::task::into_stream(app.attachment_action(Action::Choose)).is_some());
            assert!(iced_runtime::task::into_stream(app.attachment_action(Action::Choose)).is_none(), "no second picker opens");
            let archive = app.update_inner(Message::ArchiveSession(chat.id.clone(), true));
            assert!(iced_runtime::task::into_stream(archive).is_none(), "the open picker still holds archiving");

            let capture = app.attachment_action(Action::Selected(chat.id.clone(), epoch, Ok(Some(path.clone()))));
            assert!(iced_runtime::task::into_stream(capture).is_some(), "the one picker's choice is captured");
            let file = Attachment::capture(&chat.directory, &path).unwrap();
            let _ = app.attachment_action(Action::Captured(chat.id.clone(), epoch, Ok(file.clone())));
            assert_eq!(DraftFiles::load(&chat.directory).unwrap().files, vec![file]);
        });
    }

    #[test]
    fn a_cancelled_picker_releases_archiving() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = Hermes::new();
            let chat = open_chat(&mut app, "Picker cancelled");
            let epoch = app.run_id;
            let _ = app.attachment_action(Action::Choose);
            let _ = app.attachment_action(Action::Selected(chat.id.clone(), epoch, Ok(None)));
            let archive = app.update_inner(Message::ArchiveSession(chat.id.clone(), true));
            assert!(iced_runtime::task::into_stream(archive).is_some());
        });
    }

    #[test]
    fn an_outstanding_archive_blocks_late_file_selection_until_failure() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = Hermes::new();
            let chat = open_chat(&mut app, "Archive request");
            let epoch = app.run_id;
            let source = tempfile::tempdir().unwrap();
            let path = source.path().join("note.txt");
            fs::write(&path, "The picker finished after Archive").unwrap();
            let archive = app.update_inner(Message::ArchiveSession(chat.id.clone(), true));
            assert!(iced_runtime::task::into_stream(archive).is_some());
            for action in [Action::Choose, Action::Drop(path.clone()), Action::Selected(chat.id.clone(), epoch, Ok(Some(path.clone())))] {
                let capture = app.attachment_action(action);
                assert!(iced_runtime::task::into_stream(capture).is_none());
                assert_eq!(app.draft_files.pending, 0);
            }
            let duplicate = app.update_inner(Message::ArchiveSession(chat.id.clone(), true));
            assert!(iced_runtime::task::into_stream(duplicate).is_none());

            let _ = app.update_inner(Message::CatalogSessionChanged(epoch, chat.id.clone(), true, Err("Archive unavailable".into())));
            assert_eq!(app.current.as_ref().unwrap().id, chat.id);
            let capture = app.attachment_action(Action::Drop(path.clone()));
            assert!(iced_runtime::task::into_stream(capture).is_some(), "a failed archive releases the draft");
            let file = Attachment::capture(&chat.directory, &path).unwrap();
            let _ = app.attachment_action(Action::Captured(chat.id, epoch, Ok(file.clone())));
            assert_eq!(app.draft_files.pending, 0);
            assert_eq!(DraftFiles::load(&chat.directory).unwrap().files, vec![file]);
        });
    }

    #[test]
    fn late_archive_and_capture_results_leave_the_next_chat_alone() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = Hermes::new();
            let first = open_chat(&mut app, "First chat");
            let old_epoch = app.run_id;
            let archive = app.update_inner(Message::ArchiveSession(first.id.clone(), true));
            assert!(iced_runtime::task::into_stream(archive).is_some());
            let next = open_chat(&mut app, "Next chat");
            let epoch = app.run_id;
            assert_ne!(epoch, old_epoch);
            let source = tempfile::tempdir().unwrap();
            let path = source.path().join("next.txt");
            fs::write(&path, "The next chat owns this attachment").unwrap();
            let capture = app.attachment_action(Action::Drop(path.clone()));
            assert!(iced_runtime::task::into_stream(capture).is_some(), "switching releases the previous draft's archive fence");
            for result in [Ok(json!({})), Err("Late archive failure".into())] {
                let _ = app.update_inner(Message::CatalogSessionChanged(old_epoch, first.id.clone(), true, result));
                assert_eq!(app.current.as_ref().unwrap().id, next.id);
                assert_eq!(app.draft_files.pending, 1);
            }
            let file = Attachment::capture(&next.directory, &path).unwrap();
            for (owner, capture_epoch) in [(first.id.clone(), epoch), (next.id.clone(), old_epoch)] {
                let _ = app.attachment_action(Action::Captured(owner, capture_epoch, Ok(file.clone())));
                assert_eq!(app.draft_files.pending, 1);
                assert!(app.draft_files.files.is_empty());
            }
            let _ = app.attachment_action(Action::Captured(next.id.clone(), epoch, Ok(file.clone())));
            assert_eq!(app.draft_files.pending, 0);
            assert_eq!(DraftFiles::load(&next.directory).unwrap().files, vec![file]);

            let archive = app.update_inner(Message::ArchiveSession(next.id.clone(), true));
            assert!(iced_runtime::task::into_stream(archive).is_some());
            let _ = app.update_inner(Message::CatalogSessionChanged(epoch, first.id, true, Err("Another chat's result".into())));
            let capture = app.attachment_action(Action::Drop(path));
            assert!(iced_runtime::task::into_stream(capture).is_none(), "another owner cannot release the current archive fence");
        });
    }

    #[test]
    fn restoring_the_current_chat_keeps_it_open_and_other_runs_change_nothing() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = Hermes::new();
            let chat = open_chat(&mut app, "Archived chat");
            let epoch = app.run_id;
            app.current.as_mut().unwrap().archived = true;
            let restore = app.update_inner(Message::ArchiveSession(chat.id.clone(), false));
            assert!(iced_runtime::task::into_stream(restore).is_some());
            assert!(!app.draft_files.archiving(&chat.id, epoch), "restoring a chat is not archiving it");

            app.session_menu = Some(chat.id.clone());
            let _ = app.update_inner(Message::CatalogSessionChanged(epoch + 1, chat.id.clone(), false, Ok(json!({}))));
            assert_eq!(app.session_menu.as_deref(), Some(chat.id.as_str()), "a result from another run changes nothing");

            let _ = app.update_inner(Message::CatalogSessionChanged(epoch, chat.id.clone(), false, Ok(json!({}))));
            let current = app.current.as_ref().expect("the restored chat stays open");
            assert_eq!(current.id, chat.id);
            assert!(!current.archived);
            assert!(app.session_menu.is_none());
        });
    }

    #[test]
    fn draft_survives_reopen_and_removal_is_durable() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("attached.txt");
        fs::write(&path, "synthetic note").unwrap();
        let file = Attachment::capture(dir.path(), &path).unwrap();
        let mut draft = DraftFiles::load(dir.path()).unwrap();
        draft.replace(dir.path(), vec![file.clone()]).unwrap();
        assert_eq!(DraftFiles::load(dir.path()).unwrap().files, vec![file]);
        draft.replace(dir.path(), vec![]).unwrap();
        assert!(DraftFiles::load(dir.path()).unwrap().files.is_empty());
    }
}
