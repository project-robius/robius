//! Linux: a StatusNotifierItem on the session bus, which is how KDE, Xfce, Cinnamon, LXQt, COSMIC,
//! GNOME's AppIndicator extension, and bars such as Waybar show tray icons.
//!
//! The icon registers with the desktop's watcher, which tells the hosts that draw icons about it.
//! Most watchers say that there's a host even if there's none, e.g., KDE's in a GNOME session, so
//! the icon only counts as visible once a host has read it, and until that host is gone.
//!
//! One thread, `robius-system-tray`, owns the connection. It takes one message after the other, so
//! the activation token that a desktop sends right before a click is there in time. zbus is only
//! used inside `zbus::block_on` on that thread, and the app's handler is only called between two
//! such calls, which works the same with zbus on async-io or on Tokio.

mod menu;

use std::{
    collections::{HashSet, VecDeque},
    future::{poll_fn, Future},
    pin::{pin, Pin},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, PoisonError,
    },
    task::Waker,
    thread,
    time::Duration,
};

use zbus::{
    connection::Builder,
    export::futures_core::Stream,
    message::{Flags, Type},
    zvariant::{ObjectPath, Value},
    Connection, Message, MessageStream,
};

use crate::{Category, Handler, Icon, MenuItem, Result, TrayEvent, TrayIconBuilder};
use menu::Menu;

const BUS: &str = "org.freedesktop.DBus";
const WATCHER: &str = "org.kde.StatusNotifierWatcher";
const ITEM: &str = "org.kde.StatusNotifierItem";
const ITEM_PATH: &str = "/StatusNotifierItem";
const MENU: &str = "com.canonical.dbusmenu";
const MENU_PATH: &str = "/MenuBar";
/// Signals go to whoever listens.
const ALL: Option<&str> = None;

/// What the bus tells us about: a watcher that starts or exits, programs that exit, since one of
/// them can be a host, and GNOME's lock screen.
const SIGNALS: [&str; 3] = [
    "type='signal',sender='org.freedesktop.DBus',member='NameOwnerChanged',\
        arg0='org.kde.StatusNotifierWatcher'",
    "type='signal',sender='org.freedesktop.DBus',member='NameOwnerChanged',arg2=''",
    "type='signal',path='/org/gnome/ScreenSaver',interface='org.gnome.ScreenSaver',\
        member='ActiveChanged'",
];

/// The sizes that the icon comes in, which cover trays at the usual display scales.
const SIZES: [usize; 6] = [16, 22, 24, 32, 48, 64];

/// How long a tray may be gone before the icon counts as gone. A desktop's panel can restart.
const RETURN_TIME: Duration = Duration::from_secs(10);

pub(crate) struct TrayIcon {
    shared: Arc<Shared>,
}

impl TrayIcon {
    pub(crate) fn show(builder: TrayIconBuilder, handler: Handler) -> Result<Self> {
        let shared = Arc::new(Shared::default());
        let worker_shared = shared.clone();
        thread::Builder::new()
            .name("robius-system-tray".to_owned())
            .spawn(
                move || match zbus::block_on(Worker::connect(builder, worker_shared)) {
                    Ok(worker) => worker.run(&handler),
                    Err(error) => log_warn!("no tray icon without the session bus: {error}"),
                },
            )?;
        Ok(Self { shared })
    }

    pub(crate) fn is_visible(&self) -> bool {
        self.shared.is_visible.load(Ordering::Acquire)
    }

    pub(crate) fn set_icon(&self, icon: Icon) {
        self.shared.send(Request::SetIcon(icon));
    }

    pub(crate) fn set_tooltip(&self, tooltip: String) {
        self.shared.send(Request::SetTooltip(tooltip));
    }

    pub(crate) fn set_menu(&self, menu: Vec<MenuItem>) {
        self.shared.send(Request::SetMenu(menu));
    }
}

impl Drop for TrayIcon {
    fn drop(&mut self) {
        self.shared.send(Request::Close);
    }
}

/// What the worker shares with the app's threads.
#[derive(Default)]
struct Shared {
    is_visible: AtomicBool,
    inbox: Mutex<Inbox>,
}

#[derive(Default)]
struct Inbox {
    requests: VecDeque<Request>,
    /// Wakes the worker, if it waits.
    worker: Option<Waker>,
}

/// What the worker is asked to do.
enum Request {
    SetIcon(Icon),
    SetTooltip(String),
    SetMenu(Vec<MenuItem>),
    /// `RETURN_TIME` is over for the wait with this number.
    EndWait(u32),
    Close,
}

impl Shared {
    fn send(&self, request: Request) {
        let mut inbox = self.inbox.lock().unwrap_or_else(PoisonError::into_inner);
        inbox.requests.push_back(request);
        if let Some(worker) = inbox.worker.take() {
            worker.wake();
        }
    }
}

/// An icon's sizes, each with its width, its height, and its pixels.
type Pixmaps = Vec<(i32, i32, Vec<u8>)>;

struct Worker {
    connection: Connection,
    /// Everything that the bus sends us.
    messages: MessageStream,
    shared: Arc<Shared>,
    id: String,
    title: String,
    category: &'static str,
    tooltip: String,
    pixmaps: Pixmaps,
    menu: Menu,
    /// The programs that read the icon from this watcher, and still run.
    hosts: HashSet<String>,
    /// Whether GNOME's lock screen is up. It turns off the extension that shows icons.
    is_locked: bool,
    /// The number of the current wait for a tray to come back, if there's one.
    wait: Option<u32>,
    waits: u32,
    /// From the desktop, for the click that follows it.
    activation_token: Option<String>,
}

enum Input {
    Request(Request),
    Message(Message),
}

impl Worker {
    async fn connect(builder: TrayIconBuilder, shared: Arc<Shared>) -> zbus::Result<Self> {
        // zbus starts no thread for the connection, as `next_input` runs it.
        let connection = Builder::session()?.internal_executor(false).build().await?;
        let worker = Self {
            // This exists before anything is asked for, so nothing can be missed.
            messages: MessageStream::from(&connection),
            connection,
            shared,
            id: builder.id,
            title: builder.title,
            category: match builder.category {
                Category::ApplicationStatus => "ApplicationStatus",
                Category::Communications => "Communications",
                Category::SystemServices => "SystemServices",
                Category::Hardware => "Hardware",
            },
            tooltip: builder.tooltip,
            pixmaps: make_pixmaps(&builder.icon),
            menu: Menu::new(builder.menu),
            hosts: HashSet::new(),
            is_locked: false,
            wait: None,
            waits: 0,
            activation_token: None,
        };
        for rule in SIGNALS {
            let call = Message::method_call("/org/freedesktop/DBus", "AddMatch")?
                .destination(BUS)?
                .interface(BUS)?
                .with_flags(Flags::NoReplyExpected)?
                .build(&(rule,))?;
            worker.connection.send(&call).await?;
        }
        worker.register().await?;
        Ok(worker)
    }

    /// Runs until the icon is dropped, or the bus is gone.
    fn run(mut self, handler: &Handler) {
        let mut events = Vec::new();
        while let Some(input) = zbus::block_on(self.next_input()) {
            let result = match input {
                Input::Request(Request::Close) => {
                    let _ = zbus::block_on(self.connection.close());
                    return;
                }
                Input::Request(request) => zbus::block_on(self.do_request(request, &mut events)),
                Input::Message(message) => zbus::block_on(self.take(&message, &mut events)),
            };
            if let Err(error) = result {
                log_warn!("the tray icon couldn't answer the desktop: {error}");
            }
            events.drain(..).for_each(|event| handler.call(event));
        }
        if self.shared.is_visible.swap(false, Ordering::AcqRel) {
            handler.call(TrayEvent::VisibilityChanged(false));
        }
    }

    /// The next thing to do, or `None` once the bus is gone.
    async fn next_input(&mut self) -> Option<Input> {
        let Self {
            connection,
            messages,
            shared,
            ..
        } = self;
        let input = poll_fn(|cx| {
            let mut inbox = shared.inbox.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(request) = inbox.requests.pop_front() {
                return Some(Input::Request(request)).into();
            }
            inbox.worker = Some(cx.waker().clone());
            drop(inbox);
            let message = Pin::new(&mut *messages).poll_next(cx);
            message.map(|message| message?.ok().map(Input::Message))
        });
        // The connection's own tasks have to run along with it, such as the one that reads its socket.
        let mut input = pin!(input);
        let mut tasks = pin!(async {
            loop {
                connection.executor().tick().await;
            }
        });
        poll_fn(|cx| {
            let _ = tasks.as_mut().poll(cx);
            input.as_mut().poll(cx)
        })
        .await
    }

    async fn do_request(
        &mut self,
        request: Request,
        events: &mut Vec<TrayEvent>,
    ) -> zbus::Result<()> {
        match request {
            Request::SetIcon(icon) => {
                self.pixmaps = make_pixmaps(&icon);
                self.connection
                    .emit_signal(ALL, ITEM_PATH, ITEM, "NewIcon", &())
                    .await
            }
            Request::SetTooltip(tooltip) => {
                self.tooltip = tooltip;
                self.connection
                    .emit_signal(ALL, ITEM_PATH, ITEM, "NewToolTip", &())
                    .await
            }
            Request::SetMenu(items) => {
                self.menu.replace(items);
                let changed = (self.menu.revision, menu::ROOT);
                self.connection
                    .emit_signal(ALL, MENU_PATH, MENU, "LayoutUpdated", &changed)
                    .await
            }
            Request::EndWait(number) => {
                if self.wait == Some(number) {
                    self.wait = None;
                    self.set_visible(false, events);
                }
                Ok(())
            }
            Request::Close => Ok(()),
        }
    }

    /// Tells the watcher about the icon, if there's a watcher.
    async fn register(&self) -> zbus::Result<()> {
        // The spec wants a name for each icon, but sandboxes don't allow one, and every desktop
        // also takes the connection's own.
        let name = self
            .connection
            .unique_name()
            .map(|name| name.as_str())
            .unwrap_or_default();
        let call = Message::method_call("/StatusNotifierWatcher", "RegisterStatusNotifierItem")?
            .destination(WATCHER)?
            .interface(WATCHER)?
            .with_flags(Flags::NoAutoStart)?
            .build(&(name,))?;
        self.connection.send(&call).await
    }

    /// Takes a message from the bus.
    async fn take(&mut self, message: &Message, events: &mut Vec<TrayEvent>) -> zbus::Result<()> {
        let header = message.header();
        let member = header
            .member()
            .map(|member| member.as_str())
            .unwrap_or_default();
        match message.message_type() {
            Type::MethodCall => {
                let answer = self.answer(message, member, events).or_else(|error| {
                    Message::error(&header, "org.freedesktop.DBus.Error.InvalidArgs")?
                        .build(&(error.to_string(),))
                })?;
                if !header.primary().flags().contains(Flags::NoReplyExpected) {
                    self.connection.send(&answer).await?;
                }
            }
            Type::Signal if member == "NameOwnerChanged" => {
                let body = message.body();
                let (name, _, new_owner): (&str, &str, &str) = body.deserialize()?;
                if name == WATCHER {
                    // Hosts read each icon again from a new watcher.
                    self.hosts.clear();
                    if !new_owner.is_empty() {
                        self.register().await?;
                    }
                } else {
                    self.hosts.remove(name);
                }
                self.update_visibility(events);
            }
            Type::Signal if member == "ActiveChanged" => {
                self.is_locked = message.body().deserialize()?;
                self.update_visibility(events);
            }
            Type::Error => {
                let name = header
                    .error_name()
                    .map(|name| name.as_str())
                    .unwrap_or_default();
                // That's a desktop without a tray, or one that hasn't started yet.
                if name != "org.freedesktop.DBus.Error.NameHasNoOwner" {
                    log_warn!("the desktop's tray refused the icon: {message}");
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Answers a call from the desktop.
    fn answer(
        &mut self,
        call: &Message,
        member: &str,
        events: &mut Vec<TrayEvent>,
    ) -> zbus::Result<Message> {
        let header = call.header();
        let body = call.body();
        let reply = Message::method_return(&header)?;
        let path = header.path().map(|path| path.as_str()).unwrap_or_default();
        match member {
            "GetAll" => {
                let interface: &str = body.deserialize()?;
                if interface == ITEM {
                    self.add_host(&header, events);
                }
                let names = if interface == ITEM {
                    &ITEM_PROPERTIES[..]
                } else {
                    &MENU_PROPERTIES
                };
                let properties: menu::Properties = names
                    .iter()
                    .filter_map(|&name| Some((name, self.property(interface, name)?)))
                    .collect();
                reply.build(&properties)
            }
            "Get" => {
                let (interface, name): (&str, &str) = body.deserialize()?;
                if interface == ITEM && name.starts_with("Icon") {
                    self.add_host(&header, events);
                }
                match self.property(interface, name) {
                    Some(value) => reply.build(&value),
                    None => Message::error(&header, "org.freedesktop.DBus.Error.UnknownProperty")?
                        .build(&(name,)),
                }
            }
            "ProvideXdgActivationToken" => {
                self.activation_token = Some(body.deserialize()?);
                reply.build(&())
            }
            "Activate" => {
                let activation_token = self.activation_token.take();
                events.push(TrayEvent::Click { activation_token });
                reply.build(&())
            }
            "SecondaryActivate" | "Scroll" => reply.build(&()),
            "GetLayout" => {
                let (id, depth, names): (i32, i32, Vec<&str>) = body.deserialize()?;
                match self.menu.layout(id, depth, &names) {
                    Some(layout) => reply.build(&(self.menu.revision, layout)),
                    None => Err(zbus::Error::Failure(format!("no menu entry {id}"))),
                }
            }
            "GetGroupProperties" => {
                let (ids, names): (Vec<i32>, Vec<&str>) = body.deserialize()?;
                reply.build(&self.menu.all_properties(&ids, &names))
            }
            "GetProperty" => {
                let (id, name): (i32, &str) = body.deserialize()?;
                match self
                    .menu
                    .properties(id, &[name])
                    .and_then(|mut all| all.remove(name))
                {
                    Some(value) => reply.build(&value),
                    None => Err(zbus::Error::Failure(format!(
                        "no {name} for menu entry {id}"
                    ))),
                }
            }
            "Event" => {
                let (id, kind, _, _): (i32, &str, Value<'_>, u32) = body.deserialize()?;
                self.take_menu_event(id, kind, events);
                reply.build(&())
            }
            "EventGroup" => {
                let all: Vec<(i32, &str, Value<'_>, u32)> = body.deserialize()?;
                for (id, kind, _, _) in all {
                    self.take_menu_event(id, kind, events);
                }
                reply.build(&Vec::<i32>::new())
            }
            // The menu is always up to date.
            "AboutToShow" => reply.build(&false),
            "AboutToShowGroup" => reply.build(&(Vec::<i32>::new(), Vec::<i32>::new())),
            "Introspect" => reply.build(&match path {
                ITEM_PATH => include_str!("item.xml"),
                MENU_PATH => include_str!("menu.xml"),
                _ => r#"<node><node name="StatusNotifierItem"/><node name="MenuBar"/></node>"#,
            }),
            "Ping" => reply.build(&()),
            _ => Message::error(&header, "org.freedesktop.DBus.Error.UnknownMethod")?
                .build(&(member,)),
        }
    }

    fn take_menu_event(&mut self, id: i32, kind: &str, events: &mut Vec<TrayEvent>) {
        if kind != "clicked" {
            return;
        }
        if let Some(id) = self.menu.chosen(id) {
            let activation_token = self.activation_token.take();
            events.push(TrayEvent::MenuItem {
                id,
                activation_token,
            });
        }
    }

    fn property(&self, interface: &str, name: &str) -> Option<Value<'static>> {
        let no_pixmaps = || Value::from(Pixmaps::new());
        Some(match (interface, name) {
            (ITEM, "Category") => self.category.into(),
            (ITEM, "Id") => self.id.clone().into(),
            (ITEM, "Title") => self.title.clone().into(),
            (ITEM, "Status") => "Active".into(),
            (ITEM, "WindowId") => 0.into(),
            (ITEM, "IconPixmap") => self.pixmaps.clone().into(),
            (ITEM, "OverlayIconPixmap" | "AttentionIconPixmap") => no_pixmaps(),
            (
                ITEM,
                "IconThemePath" | "IconName" | "OverlayIconName" | "AttentionIconName"
                | "AttentionMovieName",
            ) => "".into(),
            (ITEM, "ToolTip") => ("", Pixmaps::new(), self.tooltip.clone(), "").into(),
            (ITEM, "ItemIsMenu") => false.into(),
            (ITEM, "Menu") => ObjectPath::from_static_str_unchecked(MENU_PATH).into(),
            (MENU, "Version") => 3u32.into(),
            (MENU, "TextDirection") => "ltr".into(),
            (MENU, "Status") => "normal".into(),
            (MENU, "IconThemePath") => Vec::<&str>::new().into(),
            _ => return None,
        })
    }

    /// Remembers the program that reads the icon as a host.
    fn add_host(&mut self, call: &zbus::message::Header<'_>, events: &mut Vec<TrayEvent>) {
        if let Some(host) = call.sender() {
            self.hosts.insert(host.to_string());
            self.update_visibility(events);
        }
    }

    fn update_visibility(&mut self, events: &mut Vec<TrayEvent>) {
        if !self.hosts.is_empty() {
            self.wait = None;
            self.set_visible(true, events);
        } else if self.is_locked {
            // The icon comes back with GNOME's own bar, once the screen is unlocked.
            self.wait = None;
        } else if self.wait.is_none() && self.shared.is_visible.load(Ordering::Acquire) {
            self.waits += 1;
            let number = self.waits;
            let shared = self.shared.clone();
            let end_wait = move || {
                thread::sleep(RETURN_TIME);
                shared.send(Request::EndWait(number));
            };
            match thread::Builder::new()
                .name("robius-system-tray-wait".to_owned())
                .spawn(end_wait)
            {
                Ok(_) => self.wait = Some(number),
                Err(_) => self.set_visible(false, events),
            }
        }
    }

    fn set_visible(&self, is_visible: bool, events: &mut Vec<TrayEvent>) {
        if self.shared.is_visible.swap(is_visible, Ordering::AcqRel) != is_visible {
            events.push(TrayEvent::VisibilityChanged(is_visible));
        }
    }
}

const ITEM_PROPERTIES: [&str; 16] = [
    "Category",
    "Id",
    "Title",
    "Status",
    "WindowId",
    "IconThemePath",
    "IconName",
    "IconPixmap",
    "OverlayIconName",
    "OverlayIconPixmap",
    "AttentionIconName",
    "AttentionIconPixmap",
    "AttentionMovieName",
    "ToolTip",
    "ItemIsMenu",
    "Menu",
];
const MENU_PROPERTIES: [&str; 4] = ["Version", "TextDirection", "Status", "IconThemePath"];

fn make_pixmaps(icon: &Icon) -> Pixmaps {
    let make = |size| {
        let mut pixels = icon.scaled_with_badge(size);
        // The desktop wants the opacity first.
        pixels
            .chunks_exact_mut(4)
            .for_each(|pixel| pixel.rotate_right(1));
        (size as i32, size as i32, pixels)
    };
    SIZES.map(make).into()
}
