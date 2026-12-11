//! A newcomer's empty chat (discovery/starter-ideas.tsx, store/starter-ideas.ts, Onboarding
//! 18695:18388, C4–C8): a greeting over the composer and four starter ideas under it, with Hide
//! ideas; once hidden, or once two chats have finished a task, Show ideas brings them back. Back
//! after a month away, the greeting says so and offers the newest chat beside Show ideas.
//!
//! A newcomer here is someone the first-time splash welcomed (not the rename splash). What the ideas know (Hide,
//! Show, the chats in which a task finished) is kept in the data folder.
use super::{Hermes, Message, Session, onboarding};
use crate::appearance::{DISPLAY_FONT, text};
use crate::portal_shell::roles;
use crate::ui::{icon, medium};
use chrono::{DateTime, Utc};
use iced::{
    Alignment, Border, Element, Fill, Task,
    widget::{button, column, container, row, text_editor},
};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, path::PathBuf, sync::Arc};

/// After this many chats in which a task finished, the ideas leave on their own.
const FINISHED_TASK_CHATS_KEPT: usize = 2;
const AWAY_AFTER_DAYS: i64 = 30;

/// The ideas in the order they show: glyph and the message it sends.
pub(super) const IDEAS: [(&str, &str); 4] = [
    ("clock", "Send me a morning briefing"),
    ("search", "Research and compare options"),
    ("file", "Summarise a long document"),
    ("archive", "Clean up my inbox"),
];

#[derive(Clone, Debug)]
pub(super) enum Action {
    Pick(usize), Hide, Show, ContinueChat(String),
    /// The check-in's suggestions: 0 and 1 are sent as tasks, 2 reopens the introduction.
    CheckInTry(usize), CheckInAnswer, CheckInDismiss, CheckInReopen,
    /// The held message's Sign up to start: Nous Portal sign in, then the message is sent.
    SignUp,
}

/// "How's Hermes going so far?" (discovery/check-in.tsx): its three things to try.
const CHECK_IN_ROWS: [(&str, &str, &str, &str); 3] = [
    ("file", "Turn a video into a page", "A useful way to save what you learn", "Try"),
    ("zap", "Keep me updated weekly", "Let a routine follow a topic for you", "Try"),
    ("refresh", "Show me around again", "Reopen the product introduction", "Open"),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum CheckIn { Answered, Dismissed }

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Choice { #[default] Auto, Hidden, Wanted }

#[derive(Default, Serialize, Deserialize)]
struct Saved {
    #[serde(default)]
    ideas: Choice,
    /// Chats in which a turn finished complete with an answer; each counts once.
    #[serde(default)]
    finished: BTreeSet<String>,
    #[serde(default)]
    check_in: Option<CheckIn>,
}

#[derive(Default)]
pub(super) struct State {
    saved: Saved,
    /// Show ideas pressed on the "away" landing, for this window.
    away_ideas: bool,
    /// The check-in brought back from the tray, for this window.
    pub(super) check_in_reopened: bool,
    /// A message held until sign in (held-exchange.tsx); nothing was sent anywhere.
    pub(super) held: Option<String>,
    held_from_composer: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Ideas { Shown, Retired }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Moment { First, Back, Away }

fn path() -> Option<PathBuf> { Session::default_dir().ok().map(|dir| dir.join("starter-ideas.json")) }

impl State {
    pub fn load() -> Self {
        let saved = path().and_then(|path| std::fs::read(path).ok()).and_then(|bytes| serde_json::from_slice(&bytes).ok()).unwrap_or_default();
        Self { saved, ..Self::default() }
    }
    fn save(&self) {
        let Some(path) = path() else { return };
        if let Some(folder) = path.parent() && std::fs::create_dir_all(folder).is_ok()
            && let Ok(file) = tempfile::NamedTempFile::new_in(folder)
            && serde_json::to_writer(file.as_file(), &self.saved).is_ok() {
            let _ = file.persist(path);
        }
    }
}

fn newcomer(app: &Hermes) -> bool { onboarding::newcomer(app) }

pub(super) fn ideas(app: &Hermes) -> Option<Ideas> {
    if !newcomer(app) { return None; }
    Some(match app.starter.saved.ideas {
        Choice::Wanted => Ideas::Shown,
        Choice::Hidden => Ideas::Retired,
        Choice::Auto if app.starter.saved.finished.len() >= FINISHED_TASK_CHATS_KEPT => Ideas::Retired,
        Choice::Auto => Ideas::Shown,
    })
}

/// The newest chat the person was in, by its last finished turn.
fn newest_chat(app: &Hermes) -> Option<(&str, DateTime<Utc>)> {
    app.sessions.iter().filter_map(|session| {
        let at = DateTime::parse_from_rfc3339(session.last_active.as_deref()?).ok()?.with_timezone(&Utc);
        Some((session.id.as_str(), at))
    }).max_by_key(|(_, at)| *at)
}

pub(super) fn moment(app: &Hermes) -> Option<Moment> {
    if !newcomer(app) { return None; }
    if app.starter.saved.finished.is_empty() { return Some(Moment::First); }
    let away = newest_chat(app).is_some_and(|(_, at)| Utc::now() - at >= chrono::Duration::days(AWAY_AFTER_DAYS));
    Some(if away { Moment::Away } else { Moment::Back })
}

/// An unsigned local Nous Portal session must wait when the free tier cannot carry the chat.
pub(super) fn sign_up_required(app: &Hermes) -> bool {
    app.connections.config.mode == crate::connections::Mode::Local
        && app.is_portal()
        && !app.portal_connected
        && !app.free_tier.sign_in_open()
}

/// Holds a message typed before sign in in place of sending it. True when it was held.
pub(super) fn hold(app: &mut Hermes, prompt: &str, from_composer: bool) -> bool {
    if prompt.is_empty() || prompt.starts_with('/') || !sign_up_required(app) { return false; }
    app.starter.held = Some(prompt.to_owned());
    app.starter.held_from_composer = from_composer;
    if from_composer { app.composer = text_editor::Content::new(); }
    true
}

/// After sign in: the held message is sent as if typed again.
pub(super) fn release(app: &mut Hermes) -> Task<Message> {
    match app.starter.held.take() {
        Some(prompt) if app.starter.held_from_composer => send(app, &prompt),
        Some(prompt) => app.send_prompt(prompt, false),
        None => Task::none(),
    }
}

/// Due once two chats have finished a task, until it is answered or dismissed.
pub(super) fn check_in_due(app: &Hermes) -> bool {
    app.starter.check_in_reopened
        || (newcomer(app) && app.starter.saved.finished.len() >= FINISHED_TASK_CHATS_KEPT && app.starter.saved.check_in.is_none())
}

/// The tray offers a check-in that was put away unanswered.
pub(super) fn check_in_reopenable(app: &Hermes) -> bool { app.starter.saved.check_in == Some(CheckIn::Dismissed) && !app.starter.check_in_reopened }

/// A turn in chat `id` finished complete with an answer: counts while the ideas can still leave.
pub(super) fn note_finished(app: &mut Hermes, id: &str) {
    if !newcomer(app) || app.starter.saved.finished.len() >= FINISHED_TASK_CHATS_KEPT { return; }
    if app.starter.saved.finished.insert(id.to_owned()) { app.starter.save(); }
}

pub(super) fn update(app: &mut Hermes, action: Action) -> Task<Message> {
    match action {
        Action::Hide => { app.starter.saved.ideas = Choice::Hidden; app.starter.save(); }
        Action::Show => { app.starter.saved.ideas = Choice::Wanted; app.starter.away_ideas = true; app.starter.save(); }
        Action::ContinueChat(id) => return app.update(Message::SelectChat(id)),
        Action::CheckInAnswer => { app.starter.check_in_reopened = false; app.starter.saved.check_in = Some(CheckIn::Answered); app.starter.save(); }
        Action::CheckInDismiss => {
            app.starter.check_in_reopened = false;
            if app.starter.saved.check_in != Some(CheckIn::Answered) { app.starter.saved.check_in = Some(CheckIn::Dismissed); app.starter.save(); }
        }
        Action::SignUp => { app.return_to_composer = true; return app.update(Message::PortalStart); }
        Action::CheckInReopen => { app.starter.check_in_reopened = true; return app.update(Message::NewChat); }
        Action::CheckInTry(2) => app.onboarding.open = true,
        Action::CheckInTry(index) => if let Some((_, task, _, _)) = CHECK_IN_ROWS.get(index) { return send(app, task); },
        // An idea is sent like a typed message, through the composer.
        Action::Pick(index) => if let Some((_, idea)) = IDEAS.get(index) { return send(app, idea); },
    }
    Task::none()
}

fn send(app: &mut Hermes, task: &str) -> Task<Message> {
    app.composer = text_editor::Content::new();
    app.composer.perform(text_editor::Action::Edit(text_editor::Edit::Paste(Arc::new(task.into()))));
    app.update(Message::Send)
}

/// The check-in, in place of the landing's heading.
fn check_in(app: &Hermes) -> Element<'_, Message> {
    let dark = app.dark;
    let act = Message::Starter;
    let mut rows = column![];
    for (index, (glyph, title, line, action)) in CHECK_IN_ROWS.into_iter().enumerate() {
        if index > 0 { rows = rows.push(container(iced::widget::Space::new().height(1)).width(Fill).style(move |_| crate::ui::panel(roles::ink(dark, 0.08), 0.0, None))); }
        let content = row![
            icon(glyph, 16, roles::ink(dark, 0.6)),
            column![text(title).size(14).color(roles::ink(dark, 0.95)), text(line).size(12).color(roles::ink(dark, 0.55))].spacing(3).width(Fill),
            text(action).size(13).font(medium()), icon("chevron-right", 11, roles::ink(dark, 0.7)),
        ].spacing(14).align_y(Alignment::Center);
        rows = rows.push(button(content).width(Fill).padding([12, 16]).on_press(act(Action::CheckInTry(index))).style(move |_, status| button::Style {
            background: matches!(status, button::Status::Hovered).then(|| roles::ink(dark, 0.04).into()), text_color: roles::ink(dark, 0.95), ..Default::default() }));
    }
    let brand = crate::shell_art::accent().fill();
    let going_well = button(text("Going well").size(13).font(medium())).padding([10, 16]).on_press(act(Action::CheckInAnswer)).style(move |_, status| button::Style {
        background: Some(if matches!(status, button::Status::Hovered) { crate::appearance::srgb_mix(brand, iced::Color::WHITE, 0.12) } else { brand }.into()),
        text_color: iced::Color::WHITE, border: Border { radius: 6.0.into(), ..Default::default() }, ..Default::default() });
    let dismiss = button(row![text("Dismiss").size(13), icon("close", 11, roles::ink(dark, 0.55))].spacing(6).align_y(Alignment::Center)).padding([4, 8])
        .on_press(act(Action::CheckInDismiss)).style(move |_, status| button::Style {
            text_color: roles::ink(dark, if matches!(status, button::Status::Hovered) { 0.9 } else { 0.55 }), ..Default::default() });
    container(column![
        text(crate::portal_shell::caption("Return visit / Check in")).size(11).font(crate::portal_shell::mono()).color(roles::ink(dark, 0.5)),
        text("How’s Hermes going so far?").size(40).font(DISPLAY_FONT).line_height(1.1),
        text("Keep going with what works, or try something new.").size(15).color(roles::ink(dark, 0.65)),
        container(rows).width(Fill).style(move |_| crate::ui::panel(roles::ink(dark, 0.04), 12.0, Some(roles::ink(dark, 0.08)))),
        row![going_well, secondary(text("Could be better").size(13).font(medium()).into(), act(Action::CheckInAnswer), dark)].spacing(10),
        dismiss,
    ].spacing(12).align_x(Alignment::Center).max_width(crate::portal_shell::COMPOSER_WIDTH)).center_x(Fill).padding(iced::Padding { bottom: 24.0, ..iced::Padding::ZERO }).into()
}

/// The held message and Hermes' answer to it, in place of the landing.
pub(super) fn held_view(app: &Hermes) -> Option<Element<'_, Message>> {
    let held = app.starter.held.as_ref()?;
    let dark = app.dark;
    let brand = crate::shell_art::accent().fill();
    let you = column![text("You · Just now").size(11).color(roles::ink(dark, 0.5)),
        container(text(held.clone()).size(15)).padding([10, 14]).style(move |_| crate::ui::panel(roles::ink(dark, 0.07), 12.0, None))]
        .spacing(6).align_x(Alignment::End).width(Fill);
    let sign_up = button(text("Sign up to start").size(14).font(medium())).padding([10, 18]).on_press(Message::Starter(Action::SignUp))
        .style(move |_, status| button::Style {
            background: Some(if matches!(status, button::Status::Hovered) { crate::appearance::srgb_mix(brand, iced::Color::WHITE, 0.12) } else { brand }.into()),
            text_color: iced::Color::WHITE, border: Border { radius: 6.0.into(), ..Default::default() }, ..Default::default() });
    let reply = column![
        text("I can do that").size(28).font(DISPLAY_FONT),
        text("Sign up and I’ll start on it right away. Your own agent will be ready in about a minute.").size(14).color(roles::ink(dark, 0.7)),
        sign_up,
    ].spacing(10);
    Some(container(column![you, reply].spacing(24).max_width(crate::portal_shell::COMPOSER_WIDTH)).center_x(Fill).padding(iced::Padding { bottom: 24.0, ..iced::Padding::ZERO }).into())
}

/// A chat opened from the list. Even an empty one is not the welcome screen: its pane is the
/// conversation, not an invitation to look around.
fn opened_chat(app: &Hermes) -> bool { app.current.is_some() && !app.fresh_draft }

/// The greeting over the composer.
pub(super) fn greeting(app: &Hermes) -> Option<Element<'_, Message>> {
    if app.starter.held.is_some() { return held_view(app); }
    let moment = moment(app)?;
    // The check-in is a welcome-screen card. It reads as the app jumping somewhere else when it
    // covers a chat you just clicked, so an auto-due one waits for the welcome screen; one brought
    // back from the tray shows wherever the user is.
    if check_in_due(app) && moment != Moment::First && (app.starter.check_in_reopened || !opened_chat(app)) {
        return Some(check_in(app));
    }
    // An opened chat shows the conversation, not the welcome screen: its greeting replacing the
    // transcript while the resume is in flight reads as the chat vanishing.
    if opened_chat(app) { return None; }
    let dark = app.dark;
    let (title, line) = match moment {
        Moment::First => ("Welcome to Hermes", "Assign a task, or pick an idea below."),
        Moment::Back if ideas(app) == Some(Ideas::Shown) => ("Welcome back.", "Assign a task, or pick an idea below."),
        Moment::Back => ("Welcome back.", "What would you like your agent to work on?"),
        Moment::Away => ("Good to see you again.", "Your chats and Library are here whenever you need them."),
    };
    let mut column = column![].spacing(10).align_x(Alignment::Center);
    if moment == Moment::First {
        column = column.push(text(crate::portal_shell::caption("Your personal agent")).size(11).font(crate::portal_shell::mono()).color(roles::ink(dark, 0.5)));
    }
    column = column.push(text(title).size(40).font(DISPLAY_FONT).line_height(1.1))
        .push(text(line).size(15).color(roles::ink(dark, 0.65)));
    Some(container(column).center_x(Fill).padding(iced::Padding { bottom: 24.0, ..iced::Padding::ZERO }).into())
}

fn secondary<'a>(content: Element<'a, Message>, message: Message, dark: bool) -> button::Button<'a, Message> {
    button(content).padding([10, 14]).on_press(message).style(move |_, status| button::Style {
        background: Some(roles::ink(dark, if matches!(status, button::Status::Hovered) { 0.10 } else { 0.05 }).into()),
        text_color: roles::ink(dark, 0.9), border: Border { radius: 6.0.into(), width: 1.0, color: roles::ink(dark, 0.08) }, ..Default::default()
    })
}

fn quiet<'a>(label: &'a str, message: Message, dark: bool) -> Element<'a, Message> {
    button(text(label).size(13)).padding([4, 8]).on_press(message).style(move |_, status| button::Style {
        text_color: roles::ink(dark, if matches!(status, button::Status::Hovered) { 0.9 } else { 0.55 }), ..Default::default()
    }).into()
}

/// The ideas under the composer, Hide ideas under them; once gone, Show ideas.
pub(super) fn ideas_view(app: &Hermes) -> Option<Element<'_, Message>> {
    if app.starter.held.is_some() { return None; }
    let state = ideas(app)?;
    let dark = app.dark;
    let act = Message::Starter;
    if moment(app) == Some(Moment::Away) && !app.starter.away_ideas {
        let mut actions = row![].spacing(10);
        if let Some((id, _)) = newest_chat(app) {
            actions = actions.push(secondary(text("Continue a recent chat").size(13).font(medium()).into(), act(Action::ContinueChat(id.to_owned())), dark));
        }
        actions = actions.push(secondary(text("Show ideas").size(13).into(), act(Action::Show), dark));
        return Some(container(actions).center_x(Fill).padding([16, 0]).into());
    }
    let body: Element<'_, Message> = match state {
        Ideas::Shown => {
            let idea = |index: usize| {
                let (glyph, label) = IDEAS[index];
                secondary(row![icon(glyph, 14, roles::ink(dark, 0.6)), text(label).size(13)].spacing(10).align_y(Alignment::Center).into(), act(Action::Pick(index)), dark).width(Fill)
            };
            column![
                row![idea(0), idea(1)].spacing(10),
                row![idea(2), idea(3)].spacing(10),
                container(quiet("Hide ideas", act(Action::Hide), dark)).center_x(Fill),
            ].spacing(10).into()
        }
        Ideas::Retired => container(quiet("Show ideas", act(Action::Show), dark)).center_x(Fill).into(),
    };
    Some(container(container(body).max_width(crate::portal_shell::COMPOSER_WIDTH)).center_x(Fill).padding([16, 0]).into())
}
