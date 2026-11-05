//! The daemon's state, and the seam where intent becomes transport traffic.
//!
//! [`Daemon`] lives on the core thread's calloop loop together with the
//! crownos-ipc service, so a request reaches the store without a lock; the
//! windows never touch it. They see it only as the [`Snapshot`]s the core
//! publishes and reach it only through [`Request`]s, which is what lets the
//! toast strip and the notification center run on another thread entirely.
//!
//! [`Snapshot`]: crate::daemon::Snapshot
//! [`Request`]: crate::daemon::Request
//!
//! # Why nothing here publishes inline
//!
//! Every `Outgoing` this module produces is appended to a queue and published
//! later, by [`drain_outgoing`](Daemon::drain_outgoing) from the event loop.
//! `CalloopService` forbids emitting through the service while inside its own
//! `dispatch`, and an IPC request reaches the store through exactly the same
//! [`NotificationSink`] methods a window's request does — so there is no way to
//! tell "safe to emit now" from "about to abort the process" at the point the
//! event is produced. Deferring all of them leaves one code path, no
//! re-entrancy and no ordering surprises.

use std::{
    cell::{Ref, RefCell, RefMut},
    rc::Rc,
};

use calloop::ping::Ping;

use crate::{
    focus::sync,
    ipc::{
        Incoming, NotificationSink, Outgoing, OutgoingSender, PhoneCommand, PhoneLink,
        crownlink_protocol::FocusInfo,
    },
    launch::{ExecLauncher, Launcher},
    model::{CloseReason, Content, Notification, NotificationId},
    store::Store,
    ui::{CardAction, MediaAction},
};

/// The only mutable state in the daemon.
///
/// Built once on the core thread and never moved afterwards; the IPC service,
/// the D-Bus channel callback and the windows' request channel all hold a
/// [`DaemonState`] handle to it.
pub struct Daemon {
    pub store: Store,
    /// How a card reaches the app it came from. Boxed so the tests can record
    /// activations instead of spawning processes.
    launcher: Box<dyn Launcher>,
    pub phone: PhoneLink,
    /// The D-Bus thread's end of the outgoing stream. Written by
    /// [`drain_outgoing`](Self::drain_outgoing)'s caller, never from here.
    pub outgoing: OutgoingSender,
    pub center_open: bool,
    /// The last Do Not Disturb state published, so a switch between two modes
    /// does not re-announce a bool that did not change.
    announced_quiet: bool,
    /// Bumped by every change a window could need to redraw for; the core
    /// publishes a fresh [`Snapshot`](crate::daemon::Snapshot) whenever it moved.
    pub version: u64,
    /// Events waiting to be published. Never drained from inside the call that
    /// produced them — see the module documentation.
    queue: Vec<Outgoing>,
    /// Wakes the event loop so the queue is drained promptly. `None` until
    /// `main` has a loop to wake, and in the tests, where nothing publishes.
    wake: Option<Ping>,
}

impl Daemon {
    /// Replaces the launcher, which the tests use to record activations rather
    /// than start anything.
    pub fn set_launcher(&mut self, launcher: Box<dyn Launcher>) {
        self.launcher = launcher;
    }

    pub fn new(store: Store, outgoing: OutgoingSender, phone: PhoneLink) -> Self {
        Self {
            store,
            launcher: Box::new(ExecLauncher),
            phone,
            outgoing,
            center_open: false,
            announced_quiet: false,
            version: 0,
            queue: Vec::new(),
            wake: None,
        }
    }

    /// Points the queue at the event loop that will drain it.
    ///
    /// Separate from [`new`](Self::new) because the loop does not exist yet
    /// when the daemon is built: the loop is made on the core thread.
    pub fn set_wake(&mut self, wake: Ping) {
        self.wake = Some(wake);
    }

    /// Marks the state dirty so every window gets a fresh snapshot.
    pub fn bump(&mut self) {
        self.version = self.version.wrapping_add(1);
    }

    /// Queues `event` for publication and wakes the loop to publish it.
    pub fn publish(&mut self, event: Outgoing) {
        log::trace!("queued {event:?}");
        self.queue.push(event);
        if let Some(wake) = &self.wake {
            wake.ping();
        }
    }

    /// Moves everything queued into `out`, oldest first.
    ///
    /// Takes the destination rather than returning a `Vec` so the queue keeps
    /// its allocation and the caller keeps its buffer; this runs on the event
    /// loop, next to the frame path.
    pub fn drain_outgoing(&mut self, out: &mut Vec<Outgoing>) {
        out.append(&mut self.queue);
    }

    /// How many events are waiting to be published.
    pub fn pending(&self) -> usize {
        self.queue.len()
    }

    /// Applies a request that arrived over a channel rather than through the
    /// sink, so the D-Bus side and the IPC side cannot drift apart.
    pub fn apply(&mut self, incoming: Incoming) {
        match incoming {
            Incoming::Post(notification) => {
                self.post(*notification);
            }
            Incoming::Close(id, reason) => self.close(id, reason),
            Incoming::OpenCenter => self.set_center_open(Some(true)),
            Incoming::CloseCenter => self.set_center_open(Some(false)),
            Incoming::ToggleCenter => self.set_center_open(None),
            Incoming::SetDoNotDisturb(enabled) => self.set_do_not_disturb(enabled),
            Incoming::SetFocusMode(name) => self.set_focus_mode(name.as_deref()),
            Incoming::DismissAll => self.dismiss_all(),
            Incoming::InvokeAction(id, action) => self.invoke_action(id, &action),
        }
    }

    /// Files a notification and returns the id it landed under.
    pub fn post(&mut self, notification: Notification) -> NotificationId {
        let id = self.store.post(notification);
        self.bump();
        id
    }

    /// Closes a notification, telling its sender why.
    ///
    /// An id the store has never heard of is ignored rather than announced: a
    /// `NotificationClosed` for a notification that never existed would make
    /// senders re-post, and the freedesktop spec has each id closed once.
    pub fn close(&mut self, id: NotificationId, reason: CloseReason) {
        if !self.store.close(id, reason) {
            log::debug!("close of unknown notification {id} ignored");
            return;
        }
        self.publish(Outgoing::Closed(id, reason));
        self.bump();
    }

    /// `Some(open)` sets the notification center's state, `None` toggles it.
    pub fn set_center_open(&mut self, open: Option<bool>) {
        let target = open.unwrap_or(!self.center_open);
        if target == self.center_open {
            return;
        }
        self.center_open = target;
        self.publish(Outgoing::CenterVisibility(target));
        self.bump();
    }

    /// Turns the built-in preset on, or ends whichever mode is in force.
    pub fn set_do_not_disturb(&mut self, enabled: bool) {
        if self.store.do_not_disturb() == enabled {
            return;
        }
        let released = self.store.set_do_not_disturb(enabled);
        self.announce_focus(released);
    }

    /// Puts a named focus mode in force, announcing it on both transports.
    ///
    /// An unknown name is logged and ignored — the store's rule, so a typo in a
    /// keybinding is not the same request as "stop being quiet".
    pub fn set_focus_mode(&mut self, name: Option<&str>) {
        if same_mode(self.store.focus_mode(), name) {
            return;
        }
        match self.store.set_focus_mode(name) {
            Ok(released) => self.announce_focus(released),
            Err(error) => log::warn!("{error}"),
        }
    }

    /// Puts the closest mode to a paired device's `focus` in force.
    ///
    /// The change is reported back to crownlink like a local one, which is what
    /// lets crownlink keep the device's stamp when the mode matches and mint a
    /// fresh one when this computer could only come close. Adopting the mode
    /// already in force changes nothing and reports nothing, so a device
    /// republishing what it adopted from here ends the exchange.
    pub fn adopt_focus(&mut self, focus: &FocusInfo) {
        let mode = sync::adopted(focus, &self.store.config().focus);
        self.set_focus_mode(mode);
    }

    /// Adopts every device focus change the phone link has read.
    pub fn adopt_focus_changes(&mut self) {
        for change in self.phone.take_focus_changes() {
            log::debug!(
                "device {:?} changed its focus to {:?}",
                change.id,
                change.focus
            );
            self.adopt_focus(&change.focus);
        }
    }

    /// Publishes the mode change, and the Do Not Disturb bool alongside it
    /// whenever the *activity* changed.
    ///
    /// A client that knows only the bool — crownbar's bell — stays exactly as
    /// correct as it was before modes existed, and switching between two modes
    /// does not flicker it off and on.
    fn announce_focus(&mut self, released: Vec<NotificationId>) {
        let quiet = self.store.do_not_disturb();
        let mode = self.store.focus_mode();
        self.phone
            .send(PhoneCommand::SetFocus(sync::reported(mode)));
        let mode = mode.map(str::to_string);
        self.publish(Outgoing::FocusModeChanged(mode));
        if quiet != self.announced_quiet {
            self.announced_quiet = quiet;
            self.publish(Outgoing::DoNotDisturbChanged(quiet));
        }
        if !released.is_empty() {
            log::debug!("ending the focus mode delivered {} held", released.len());
        }
        self.bump();
    }

    /// Dismisses every live toast the deck for `key` holds.
    pub fn dismiss_group(&mut self, key: &str) {
        let dismissed = self.store.dismiss_group(key);
        if dismissed.is_empty() {
            return;
        }
        for id in dismissed {
            self.publish(Outgoing::Closed(id, CloseReason::Dismissed));
        }
        self.bump();
    }

    /// Empties the deck for `key` out of the center.
    pub fn clear_group(&mut self, key: &str) {
        self.store.clear_group(key);
        self.bump();
    }

    /// Clears the toast stack, announcing every notification it took down.
    pub fn dismiss_all(&mut self) {
        let dismissed = self.store.dismiss_all();
        if dismissed.is_empty() {
            return;
        }
        for id in dismissed {
            self.publish(Outgoing::Closed(id, CloseReason::Dismissed));
        }
        self.bump();
    }

    /// Empties the notification center. The toasts on screen are left alone.
    pub fn clear_history(&mut self) {
        self.store.clear_history();
        self.bump();
    }

    /// Invokes a named action on behalf of the user, then retires the card.
    ///
    /// The notification is closed because the user has answered it — leaving it
    /// on screen after its action fired is how a toast ends up being clicked
    /// twice, and the spec's own `ActionInvoked` example closes it too. A
    /// resident one stays: the spec keeps it until its sender or the user
    /// removes it, and a "Try again" on a loader must not take the loader down.
    pub fn invoke_action(&mut self, id: NotificationId, action: &str) {
        let Some(entry) = self.store.get(id) else {
            log::debug!("action {action:?} on unknown notification {id} ignored");
            return;
        };
        let resident = entry.notification.resident;
        self.publish(Outgoing::ActionInvoked(id, action.to_string()));
        if !resident {
            self.close(id, CloseReason::Dismissed);
        }
    }

    /// Carries out everything about `action` that reaches past the window it
    /// was clicked in. Reply fields, menus and decks are the windows' own
    /// business and leave the daemon untouched.
    pub fn perform(&mut self, id: NotificationId, action: &CardAction) {
        if let Some(command) = self
            .store
            .get(id)
            .and_then(|entry| phone_command(&entry.notification.content, action))
        {
            self.phone.send(command);
        }

        match action {
            CardAction::Activate => self.activate(id),
            CardAction::Invoke(key) => self.invoke_action(id, key),
            // Answering or hanging up ends the card's reason to exist; the
            // phone command has already gone out above.
            CardAction::Dismiss | CardAction::Answer | CardAction::Decline => {
                self.close(id, CloseReason::Dismissed)
            }
            // A transport button leaves the card up — the whole point of a
            // now-playing card is to be pressed again.
            CardAction::Media(_) => self.bump(),
            CardAction::FocusReply
            | CardAction::SubmitReply
            | CardAction::ToggleStack(_)
            | CardAction::ClearStack(_)
            | CardAction::ToggleMenu => {}
        }
    }

    /// Publishes an inline reply and retires the card that carried it.
    ///
    /// An all-whitespace reply is treated as a mis-click: sending it would put
    /// an empty message in someone's conversation, which is worse than losing a
    /// keystroke.
    pub fn submit_reply(&mut self, id: NotificationId, text: String) {
        if text.trim().is_empty() {
            log::debug!("empty reply to notification {id} discarded");
            return;
        }
        let command = self
            .store
            .get(id)
            .and_then(|entry| reply_command(&entry.notification.content, &text));
        if let Some(command) = command {
            self.phone.send(command);
        }
        self.publish(Outgoing::Replied(id, text));
        self.close(id, CloseReason::Dismissed);
    }

    /// A bare click on the card body: the default action if the sender offered
    /// one, otherwise just a dismissal.
    fn activate(&mut self, id: NotificationId) {
        let Some(notification) = self.store.get(id).map(|entry| &entry.notification) else {
            return;
        };
        // An app that declared a default action wants to handle activation
        // itself, so publishing the action is the whole of the job. Only a
        // notification that claimed none gets its app launched for it.
        if let Some(key) = notification
            .default_action()
            .map(|action| action.key.clone())
        {
            self.invoke_action(id, &key);
            return;
        }
        let entry = notification.app.desktop_entry.clone();
        if let Some(entry) = entry
            && let Err(error) = self.launcher.activate(&entry)
        {
            log::debug!("activating {entry:?} for notification {id} failed: {error}");
        }
        self.close(id, CloseReason::Dismissed);
    }
}

/// A handle to the daemon's state, cheap to clone and safe to hold in every
/// callback and service on the core thread.
#[derive(Clone)]
pub struct DaemonState(Rc<RefCell<Daemon>>);

impl DaemonState {
    pub fn new(daemon: Daemon) -> Self {
        Self(Rc::new(RefCell::new(daemon)))
    }

    pub fn borrow(&self) -> Ref<'_, Daemon> {
        self.0.borrow()
    }

    pub fn borrow_mut(&self) -> RefMut<'_, Daemon> {
        self.0.borrow_mut()
    }

    /// Marks state dirty so every window gets a fresh snapshot.
    pub fn bump(&self) {
        self.borrow_mut().bump();
    }

    pub fn version(&self) -> u64 {
        self.borrow().version
    }
}

/// The sink both transports are written against.
///
/// Every method is the corresponding [`Daemon`] one, so an IPC request and a
/// D-Bus request that mean the same thing cannot behave differently.
impl NotificationSink for DaemonState {
    fn post(&mut self, notification: Notification) -> NotificationId {
        self.borrow_mut().post(notification)
    }

    fn close(&mut self, id: NotificationId, reason: CloseReason) {
        self.borrow_mut().close(id, reason);
    }

    fn set_center_open(&mut self, open: Option<bool>) {
        self.borrow_mut().set_center_open(open);
    }

    fn set_do_not_disturb(&mut self, enabled: bool) {
        self.borrow_mut().set_do_not_disturb(enabled);
    }

    fn set_focus_mode(&mut self, name: Option<&str>) {
        self.borrow_mut().set_focus_mode(name);
    }

    fn dismiss_all(&mut self) {
        self.borrow_mut().dismiss_all();
    }

    fn invoke_action(&mut self, id: NotificationId, action: &str) {
        self.borrow_mut().invoke_action(id, action);
    }
}

/// Whether two mode names name the same mode; the store matches them
/// ignoring case.
fn same_mode(current: Option<&str>, requested: Option<&str>) -> bool {
    match (current, requested) {
        (Some(current), Some(requested)) => current.eq_ignore_ascii_case(requested),
        (current, requested) => current == requested,
    }
}

/// The phone command a card action asks for, if any.
///
/// This is the one place `ui` and `ipc` meet: [`CardAction`] deliberately names
/// no transport type, so that a card can be asserted on without a socket, and
/// the translation is stated once here rather than in each window. The
/// notification's [`Content`] is needed because answering addresses a specific
/// call and replying a specific conversation — the action alone does not say
/// which.
pub fn phone_command(content: &Content, action: &CardAction) -> Option<PhoneCommand> {
    match action {
        CardAction::Answer => match content {
            Content::Call(call) => Some(PhoneCommand::Pickup(call.call_id.clone())),
            _ => None,
        },
        CardAction::Decline => match content {
            Content::Call(call) => Some(PhoneCommand::Decline(call.call_id.clone())),
            _ => None,
        },
        CardAction::Media(media) => Some(match media {
            MediaAction::Play => PhoneCommand::Play,
            MediaAction::Pause => PhoneCommand::Pause,
            MediaAction::Next => PhoneCommand::Next,
            MediaAction::Previous => PhoneCommand::Previous,
            MediaAction::Seek(percent) => PhoneCommand::Seek(*percent),
        }),
        CardAction::Activate
        | CardAction::ToggleStack(_)
        | CardAction::ClearStack(_)
        | CardAction::ToggleMenu
        | CardAction::Dismiss
        | CardAction::Invoke(_)
        | CardAction::FocusReply
        | CardAction::SubmitReply => None,
    }
}

/// The command that sends `text` back to the conversation `content` came from.
///
/// `None` for anything but a chat card: a reply typed into something that is
/// not a conversation has nowhere to go, and guessing a destination would send
/// a private message to whatever the phone happened to think was current.
pub fn reply_command(content: &Content, text: &str) -> Option<PhoneCommand> {
    match content {
        Content::Chat(chat) => Some(PhoneCommand::Reply {
            conversation_id: chat.conversation_id.clone(),
            text: text.to_string(),
        }),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::focus::FocusModes;
    use crate::ipc::crownlink_protocol::FocusMode as DeviceFocus;
    use crate::{
        model::{Action, ActionKind, Call, Chat, Music},
        store::StoreConfig,
    };
    use chrono::Local;

    fn shared() -> Daemon {
        let (outgoing, _receiver) = async_channel::unbounded();
        Daemon::new(
            Store::new(StoreConfig::default()),
            outgoing,
            PhoneLink::unreachable(),
        )
    }

    fn state() -> DaemonState {
        DaemonState::new(shared())
    }

    fn notification(app: &str) -> Notification {
        Notification::builder(app).summary("Ada").build()
    }

    fn drained(shared: &mut Daemon) -> Vec<Outgoing> {
        let mut out = Vec::new();
        shared.drain_outgoing(&mut out);
        out
    }

    /// The published events as strings, which is enough to assert order and
    /// identity without `Outgoing` having to be `PartialEq`.
    fn published(shared: &mut Daemon) -> Vec<String> {
        drained(shared)
            .into_iter()
            .map(|event| format!("{event:?}"))
            .collect()
    }

    fn call(call_id: &str) -> Content {
        Content::Call(Call {
            call_id: call_id.to_string(),
            contact: "Ada".to_string(),
            number: "+44".to_string(),
            avatar: None,
        })
    }

    fn chat(conversation_id: &str) -> Content {
        Content::Chat(Chat {
            conversation_id: conversation_id.to_string(),
            sender: "Ada".to_string(),
            avatar: None,
            sent_at: Local::now(),
        })
    }

    #[test]
    fn posting_through_the_sink_files_the_notification_and_bumps_the_version() {
        let mut state = state();
        let before = state.version();

        let id = state.post(notification("Mail"));

        assert_ne!(id, 0);
        assert_eq!(state.borrow().store.toasts().len(), 1);
        assert!(
            state.version() > before,
            "the windows were not told to redraw: {} -> {}",
            before,
            state.version()
        );
        assert_eq!(
            state.borrow().pending(),
            0,
            "posting is not something to announce; the transport already knows"
        );
    }

    #[test]
    fn closing_through_the_sink_publishes_exactly_one_closed_event() {
        let mut state = state();
        let id = state.post(notification("Mail"));

        state.close(id, CloseReason::Closed);
        assert_eq!(
            published(&mut state.borrow_mut()),
            vec![format!("{:?}", Outgoing::Closed(id, CloseReason::Closed))]
        );

        state.close(id, CloseReason::Closed);
        assert_eq!(
            state.borrow().pending(),
            1,
            "the second close hit history, which is still a close"
        );
        state.close(999, CloseReason::Closed);
        assert_eq!(
            state.borrow().pending(),
            1,
            "an id that was never posted must not be announced"
        );
    }

    #[test]
    fn the_center_is_set_by_some_and_toggled_by_none() {
        let mut state = state();

        state.set_center_open(Some(true));
        assert!(state.borrow().center_open);
        state.set_center_open(Some(true));
        state.set_center_open(None);
        assert!(!state.borrow().center_open);

        assert_eq!(
            published(&mut state.borrow_mut()),
            vec![
                format!("{:?}", Outgoing::CenterVisibility(true)),
                format!("{:?}", Outgoing::CenterVisibility(false)),
            ],
            "setting the state it is already in must not announce anything"
        );
    }

    #[test]
    fn do_not_disturb_is_announced_only_when_it_actually_changes() {
        let mut state = state();

        state.set_do_not_disturb(true);
        state.set_do_not_disturb(true);
        assert!(state.borrow().store.do_not_disturb());

        // Do Not Disturb is the built-in mode, so it announces both — once.
        assert_eq!(
            published(&mut state.borrow_mut()),
            vec![
                format!(
                    "{:?}",
                    Outgoing::FocusModeChanged(Some(FocusModes::DO_NOT_DISTURB.to_string()))
                ),
                format!("{:?}", Outgoing::DoNotDisturbChanged(true)),
            ]
        );
    }

    #[test]
    fn switching_between_two_modes_leaves_the_do_not_disturb_bool_alone() {
        let mut state = state();
        state.set_do_not_disturb(true);
        let _ = published(&mut state.borrow_mut());

        state.borrow_mut().set_focus_mode(None);
        let ending = published(&mut state.borrow_mut());
        assert_eq!(
            ending,
            vec![
                format!("{:?}", Outgoing::FocusModeChanged(None)),
                format!("{:?}", Outgoing::DoNotDisturbChanged(false)),
            ],
            "ending a mode has to tell a client that knows only the bool"
        );
    }

    #[test]
    fn an_unknown_focus_mode_leaves_the_active_one_alone() {
        let mut state = state();
        state.set_do_not_disturb(true);
        let _ = published(&mut state.borrow_mut());

        state.borrow_mut().set_focus_mode(Some("does-not-exist"));
        assert!(
            state.borrow().store.do_not_disturb(),
            "a typo is not a request to stop being quiet"
        );
        assert!(published(&mut state.borrow_mut()).is_empty());
    }

    fn device_focus(mode: DeviceFocus) -> FocusInfo {
        FocusInfo {
            mode,
            until_unix_ms: None,
        }
    }

    fn reported_focus(daemon: &Daemon) -> Vec<FocusInfo> {
        daemon
            .phone
            .pending_commands()
            .filter_map(|command| match command {
                PhoneCommand::SetFocus(focus) => Some(focus.clone()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_local_focus_change_is_reported_to_crownlink() {
        let mut state = state();

        state.set_do_not_disturb(true);
        assert_eq!(
            reported_focus(&state.borrow()),
            [device_focus(DeviceFocus::DoNotDisturb)]
        );

        state.set_do_not_disturb(false);
        assert_eq!(
            reported_focus(&state.borrow()),
            [device_focus(DeviceFocus::Off)],
            "only the mode now in force is worth publishing"
        );
    }

    #[test]
    fn adopting_a_device_focus_reports_it_back_once_and_then_stops() {
        let mut daemon = shared();
        let quiet = device_focus(DeviceFocus::DoNotDisturb);

        daemon.adopt_focus(&quiet);
        assert!(daemon.store.do_not_disturb());
        assert_eq!(reported_focus(&daemon), std::slice::from_ref(&quiet));
        assert_eq!(drained(&mut daemon).len(), 2, "the mode and the bool");

        daemon.adopt_focus(&quiet);
        assert!(
            drained(&mut daemon).is_empty(),
            "the device echoing the adopted mode must not start another round"
        );
    }

    #[test]
    fn a_device_mode_unknown_here_is_adopted_as_do_not_disturb_and_reported_as_such() {
        let mut daemon = shared();

        daemon.adopt_focus(&device_focus(DeviceFocus::Named("sleep".to_string())));

        assert_eq!(daemon.store.focus_mode(), Some(FocusModes::DO_NOT_DISTURB));
        assert_eq!(
            reported_focus(&daemon),
            [device_focus(DeviceFocus::DoNotDisturb)],
            "the device learns what this computer could really do"
        );
    }

    #[test]
    fn a_device_ending_its_focus_ends_the_mode_here() {
        let mut daemon = shared();
        daemon.set_do_not_disturb(true);

        daemon.adopt_focus(&device_focus(DeviceFocus::Off));

        assert!(!daemon.store.do_not_disturb());
        assert_eq!(reported_focus(&daemon), [device_focus(DeviceFocus::Off)]);
    }

    #[test]
    fn a_mode_named_in_another_case_is_the_mode_already_in_force() {
        let mut daemon = shared();
        daemon.set_do_not_disturb(true);
        let _ = drained(&mut daemon);

        daemon.set_focus_mode(Some("Do-Not-Disturb"));
        assert!(drained(&mut daemon).is_empty());
    }

    #[test]
    fn dismiss_all_announces_every_toast_it_took_down_and_nothing_more() {
        let mut state = state();
        let first = state.post(notification("Mail"));
        let second = state.post(notification("Chat"));
        let _ = published(&mut state.borrow_mut());

        state.dismiss_all();
        assert_eq!(
            published(&mut state.borrow_mut()),
            vec![
                format!("{:?}", Outgoing::Closed(first, CloseReason::Dismissed)),
                format!("{:?}", Outgoing::Closed(second, CloseReason::Dismissed)),
            ]
        );

        state.dismiss_all();
        assert_eq!(
            state.borrow().pending(),
            0,
            "an empty stack has nothing to announce"
        );
    }

    #[test]
    fn invoking_an_action_announces_it_and_then_retires_the_notification() {
        let mut state = state();
        let id = state.post(notification("Mail"));
        let _ = published(&mut state.borrow_mut());

        state.invoke_action(id, "archive");
        assert_eq!(
            published(&mut state.borrow_mut()),
            vec![
                format!("{:?}", Outgoing::ActionInvoked(id, "archive".to_string())),
                format!("{:?}", Outgoing::Closed(id, CloseReason::Dismissed)),
            ],
            "the action must be announced before the close it causes"
        );

        state.invoke_action(4242, "archive");
        assert_eq!(
            state.borrow().pending(),
            0,
            "an action on a notification nobody has must not be announced"
        );
    }

    #[test]
    fn invoking_an_action_on_a_resident_notification_leaves_it_on_screen() {
        let mut state = state();
        let id = state.post(Notification::builder("Android apps").resident(true).build());

        state.invoke_action(id, "retry");
        assert_eq!(
            published(&mut state.borrow_mut()),
            vec![format!(
                "{:?}",
                Outgoing::ActionInvoked(id, "retry".to_string())
            )],
            "a resident notification is announced, never closed"
        );
        assert_eq!(state.borrow().store.toasts().len(), 1);
    }

    #[test]
    fn clicking_a_resident_notification_with_a_default_action_keeps_it() {
        let mut shared = shared();
        let id = shared.post(
            Notification::builder("Android apps")
                .resident(true)
                .action(Action {
                    key: "default".to_string(),
                    label: "Open".to_string(),
                    kind: ActionKind::Default,
                })
                .build(),
        );

        shared.perform(id, &CardAction::Activate);
        assert_eq!(
            published(&mut shared),
            vec![format!(
                "{:?}",
                Outgoing::ActionInvoked(id, "default".to_string())
            )]
        );
        assert_eq!(shared.store.toasts().len(), 1);
    }

    #[test]
    fn applying_an_incoming_message_does_exactly_what_the_sink_method_does() {
        let mut through_sink = state();
        let mut through_channel = shared();

        let id = through_sink.post(notification("Mail"));
        let mut posted = notification("Mail");
        posted.id = id;
        through_channel.apply(Incoming::Post(Box::new(posted)));

        through_sink.set_do_not_disturb(true);
        through_channel.apply(Incoming::SetDoNotDisturb(true));

        through_sink.set_center_open(None);
        through_channel.apply(Incoming::ToggleCenter);

        through_sink.invoke_action(id, "archive");
        through_channel.apply(Incoming::InvokeAction(id, "archive".to_string()));

        through_sink.dismiss_all();
        through_channel.apply(Incoming::DismissAll);

        assert_eq!(
            published(&mut through_sink.borrow_mut()),
            published(&mut through_channel),
            "the two transports diverged"
        );
        assert_eq!(
            through_sink.borrow().center_open,
            through_channel.center_open
        );
        assert_eq!(
            through_sink.borrow().store.history().len(),
            through_channel.store.history().len()
        );
    }

    #[test]
    fn every_close_variant_of_apply_matches_its_sink_method() {
        let mut sink = state();
        let mut channel = shared();
        let id = sink.post(notification("Mail"));
        let mut same = notification("Mail");
        same.id = id;
        channel.apply(Incoming::Post(Box::new(same)));

        sink.close(id, CloseReason::Expired);
        channel.apply(Incoming::Close(id, CloseReason::Expired));

        sink.set_center_open(Some(true));
        channel.apply(Incoming::OpenCenter);
        sink.set_center_open(Some(false));
        channel.apply(Incoming::CloseCenter);

        assert_eq!(published(&mut sink.borrow_mut()), published(&mut channel));
    }

    #[test]
    fn publishing_queues_in_order_and_draining_empties_the_queue() {
        let mut shared = shared();

        shared.publish(Outgoing::CenterVisibility(true));
        shared.publish(Outgoing::DoNotDisturbChanged(true));
        shared.publish(Outgoing::Closed(7, CloseReason::Expired));
        assert_eq!(shared.pending(), 3);

        let mut out = vec![Outgoing::Replied(1, "first".to_string())];
        shared.drain_outgoing(&mut out);

        assert_eq!(
            out.iter().map(|e| format!("{e:?}")).collect::<Vec<_>>(),
            vec![
                format!("{:?}", Outgoing::Replied(1, "first".to_string())),
                format!("{:?}", Outgoing::CenterVisibility(true)),
                format!("{:?}", Outgoing::DoNotDisturbChanged(true)),
                format!("{:?}", Outgoing::Closed(7, CloseReason::Expired)),
            ],
            "draining appended in the wrong order"
        );
        assert_eq!(shared.pending(), 0, "draining did not empty the queue");

        let mut again = Vec::new();
        shared.drain_outgoing(&mut again);
        assert!(again.is_empty(), "a second drain produced {again:?}");
    }

    #[test]
    fn every_card_action_translates_to_the_phone_command_it_names() {
        let call = call("call-42");

        assert_eq!(
            phone_command(&call, &CardAction::Answer),
            Some(PhoneCommand::Pickup("call-42".to_string()))
        );
        assert_eq!(
            phone_command(&call, &CardAction::Decline),
            Some(PhoneCommand::Decline("call-42".to_string()))
        );

        for (action, expected) in [
            (MediaAction::Play, PhoneCommand::Play),
            (MediaAction::Pause, PhoneCommand::Pause),
            (MediaAction::Next, PhoneCommand::Next),
            (MediaAction::Previous, PhoneCommand::Previous),
            (MediaAction::Seek(37), PhoneCommand::Seek(37)),
        ] {
            assert_eq!(
                phone_command(&Content::General, &CardAction::Media(action)),
                Some(expected),
                "{action:?} did not reach the phone"
            );
        }

        for action in [
            CardAction::Activate,
            CardAction::Dismiss,
            CardAction::Invoke("archive".to_string()),
            CardAction::FocusReply,
            CardAction::SubmitReply,
        ] {
            assert_eq!(
                phone_command(&call, &action),
                None,
                "{action:?} is not the phone's business"
            );
        }
    }

    /// Answering something that is not a call has no call id to answer, and
    /// inventing one would hang up on whatever the phone was really doing.
    #[test]
    fn answering_a_card_that_is_not_a_call_sends_nothing() {
        assert_eq!(phone_command(&Content::General, &CardAction::Answer), None);
        assert_eq!(phone_command(&chat("thread-1"), &CardAction::Decline), None);
    }

    #[test]
    fn a_reply_is_addressed_to_the_conversation_it_came_from() {
        assert_eq!(
            reply_command(&chat("thread-1"), "on my way"),
            Some(PhoneCommand::Reply {
                conversation_id: "thread-1".to_string(),
                text: "on my way".to_string(),
            })
        );
        assert_eq!(reply_command(&Content::General, "on my way"), None);
        assert_eq!(reply_command(&call("call-42"), "on my way"), None);
    }

    #[test]
    fn performing_a_call_action_sends_the_command_and_takes_the_card_down() {
        let mut shared = shared();
        let id = shared.post(
            Notification::builder("Phone")
                .content(call("call-42"))
                .build(),
        );
        let _ = published(&mut shared);

        shared.perform(id, &CardAction::Answer);
        assert_eq!(
            shared.phone.queued(),
            1,
            "the pickup did not reach the phone link"
        );
        assert_eq!(
            published(&mut shared),
            vec![format!(
                "{:?}",
                Outgoing::Closed(id, CloseReason::Dismissed)
            )]
        );
    }

    #[test]
    fn a_transport_button_leaves_the_card_on_screen() {
        let mut shared = shared();
        let id = shared.post(
            Notification::builder("Spotify")
                .content(Content::Music(Music {
                    title: "Blue Monday".to_string(),
                    artist: "New Order".to_string(),
                    album_art: None,
                    playing: true,
                    percent: 10,
                }))
                .build(),
        );

        shared.perform(id, &CardAction::Media(MediaAction::Pause));
        assert_eq!(shared.store.toasts().len(), 1, "the card was dismissed");
        assert_eq!(shared.phone.queued(), 1);
    }

    #[test]
    fn clicking_the_body_invokes_the_default_action_when_the_sender_offered_one() {
        let mut shared = shared();
        let with_default = shared.post(
            Notification::builder("Mail")
                .action(Action {
                    key: "default".to_string(),
                    label: "Open".to_string(),
                    kind: ActionKind::Default,
                })
                .build(),
        );
        let bare = shared.post(notification("Chat"));
        let _ = published(&mut shared);

        shared.perform(with_default, &CardAction::Activate);
        shared.perform(bare, &CardAction::Activate);

        assert_eq!(
            published(&mut shared),
            vec![
                format!(
                    "{:?}",
                    Outgoing::ActionInvoked(with_default, "default".to_string())
                ),
                format!(
                    "{:?}",
                    Outgoing::Closed(with_default, CloseReason::Dismissed)
                ),
                format!("{:?}", Outgoing::Closed(bare, CloseReason::Dismissed)),
            ]
        );
    }

    #[test]
    fn a_reply_is_published_sent_to_the_phone_and_closes_its_card() {
        let mut shared = shared();
        let id = shared.post(
            Notification::builder("Signal")
                .content(chat("thread-1"))
                .build(),
        );
        let _ = published(&mut shared);

        shared.submit_reply(id, "on my way".to_string());

        assert_eq!(shared.phone.queued(), 1);
        assert_eq!(
            published(&mut shared),
            vec![
                format!("{:?}", Outgoing::Replied(id, "on my way".to_string())),
                format!("{:?}", Outgoing::Closed(id, CloseReason::Dismissed)),
            ]
        );
    }

    #[test]
    fn an_empty_reply_is_a_mis_click_and_goes_nowhere() {
        let mut shared = shared();
        let id = shared.post(
            Notification::builder("Signal")
                .content(chat("thread-1"))
                .build(),
        );
        let _ = published(&mut shared);

        shared.submit_reply(id, "   \n".to_string());
        assert_eq!(shared.phone.queued(), 0);
        assert!(published(&mut shared).is_empty());
        assert_eq!(shared.store.toasts().len(), 1, "the card was taken down");
    }

    #[test]
    fn focusing_a_reply_is_left_entirely_to_the_window() {
        let mut shared = shared();
        let id = shared.post(
            Notification::builder("Signal")
                .content(chat("thread-1"))
                .build(),
        );
        let _ = published(&mut shared);

        shared.perform(id, &CardAction::FocusReply);
        assert!(published(&mut shared).is_empty());
        assert_eq!(shared.store.toasts().len(), 1);
    }

    #[test]
    fn the_version_counter_rises_on_every_change_and_stands_still_otherwise() {
        let mut shared = shared();
        let mut previous = shared.version;
        let mut moved = |shared: &Daemon| {
            let changed = shared.version != previous;
            previous = shared.version;
            changed
        };

        let id = shared.post(notification("Mail"));
        assert!(moved(&shared), "posting");
        shared.set_center_open(Some(true));
        assert!(moved(&shared), "opening the center");
        shared.set_center_open(Some(true));
        assert!(!moved(&shared), "opening an already-open center");
        shared.set_do_not_disturb(true);
        assert!(moved(&shared), "turning Do Not Disturb on");
        shared.close(id, CloseReason::Dismissed);
        assert!(moved(&shared), "closing");
        shared.close(id, CloseReason::Dismissed);
        assert!(moved(&shared), "closing the history copy");
        shared.close(id, CloseReason::Dismissed);
        assert!(!moved(&shared), "closing something that is already gone");
        shared.clear_history();
        assert!(moved(&shared), "clearing history");
    }

    /// The counter is what the core compares before publishing a snapshot, so
    /// a change through any handle has to be visible through every other.
    #[test]
    fn a_bump_through_one_handle_is_visible_through_every_other() {
        let state = state();
        let other = state.clone();
        let before = other.version();

        state.bump();
        assert_eq!(other.version(), before + 1);
    }

    /// A launcher that records what it was asked to start.
    #[derive(Clone, Default)]
    struct Recorder(Rc<RefCell<Vec<String>>>);

    impl crate::launch::Launcher for Recorder {
        fn activate(&self, entry: &str) -> crate::error::Result<()> {
            self.0.borrow_mut().push(entry.to_string());
            Ok(())
        }
    }

    fn with_entry(app: &str, entry: &str) -> Notification {
        Notification::builder(app).desktop_entry(entry).build()
    }

    #[test]
    fn activating_a_card_with_no_default_action_launches_its_app() {
        let launched = Recorder::default();
        let mut state = shared();
        state.set_launcher(Box::new(launched.clone()));

        let id = state.post(with_entry("Mail", "org.mozilla.thunderbird"));
        state.perform(id, &CardAction::Activate);

        assert_eq!(*launched.0.borrow(), vec!["org.mozilla.thunderbird"]);
        assert!(
            state.store.toasts().next().is_none(),
            "an activated card still leaves the screen"
        );
    }

    #[test]
    fn an_app_that_declared_a_default_action_is_left_to_handle_it() {
        let launched = Recorder::default();
        let mut state = shared();
        state.set_launcher(Box::new(launched.clone()));

        let id = state.post(
            Notification::builder("Mail")
                .desktop_entry("org.mozilla.thunderbird")
                .action(Action {
                    key: "default".to_string(),
                    label: "Open".to_string(),
                    kind: ActionKind::Default,
                })
                .build(),
        );
        state.perform(id, &CardAction::Activate);

        assert!(
            launched.0.borrow().is_empty(),
            "the app wanted to handle this itself"
        );
        assert!(
            published(&mut state)
                .iter()
                .any(|event| event.contains("ActionInvoked")),
            "the action it declared was not published"
        );
    }

    #[test]
    fn a_notification_with_no_desktop_entry_launches_nothing() {
        let launched = Recorder::default();
        let mut state = shared();
        state.set_launcher(Box::new(launched.clone()));

        let id = state.post(notification("Mail"));
        state.perform(id, &CardAction::Activate);
        assert!(launched.0.borrow().is_empty());
    }
}
