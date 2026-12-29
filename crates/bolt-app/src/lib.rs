//! The Bolt TV application, without what is special to a system.

mod channels;
mod config;
mod control;
mod grid;
mod languages;
mod password;
mod video_surface;

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use bolt_enigma2::{Bouquet, Channel, Client, Event};
use bolt_media::output::AudioOutput;
use bolt_media::player::{Output, SoundChoice, Status};
use bolt_media::subtitle::{self, Content};
use bolt_media::ts::{Codec, Track};
use chrono::{Local, TimeZone};
use slint::platform::{Key, WindowEvent};
use slint::{ComponentHandle, Model, ModelRc, Timer, TimerMode, VecModel};

use channels::{FAVOURITES, Place};
use config::{Config, SoundTrack, SubtitleTrack};
use control::Control;
use grid::{Programmes, View};
use password::Account;
use video_surface::VideoSurface;

pub use config::set_folder;

slint::include_modules!();

const BANNER_TIME: Duration = Duration::from_secs(5);
/// More matches than anyone would scroll through.
const MOST_RESULTS: usize = 200;
const GUIDE_REFRESH: Duration = Duration::from_secs(60);
const NO_INFORMATION: &str = "No programme information";
/// The grid is loaded afresh when it is opened after this long.
const GRID_FRESH: Duration = Duration::from_secs(600);

static TELEVISION: AtomicBool = AtomicBool::new(false);

/// Says whether this is a television with a remote control.
pub fn set_television(television: bool) {
    TELEVISION.store(television, Ordering::Relaxed);
}

/// Receives left, top, width and height of the picture.
type Mover = Box<dyn Fn([f32; 4])>;

thread_local! {
    static MOVER: RefCell<Option<Mover>> = const { RefCell::new(None) };
    /// Lets results from other threads find the application again.
    static APP: RefCell<Option<Rc<App>>> = const { RefCell::new(None) };
}

/// Sets what to do when the picture moves within the window, in logical pixels.
/// Must be called in the thread of the interface, before [`run`].
pub fn on_video_moved(action: impl Fn([f32; 4]) + 'static) {
    MOVER.set(Some(Box::new(action)));
}

/// Says whether the interface can be seen at all. While it cannot, the channel
/// stops, which leaves the tuner to others. Must be called in the thread of the
/// interface.
pub fn set_shown(shown: bool) {
    if let Some(app) = APP.with_borrow(Clone::clone) {
        app.set_shown(shown);
    }
}

/// Entries that follow the fixed ones at the top of a menu.
enum Menu {
    /// What else there is to do while watching.
    Options(Vec<Choice>),
    /// After `Automatic`.
    Sound(Vec<Track>),
    /// After `Automatic` and `Off`.
    Subtitles(Vec<subtitle::Id>),
}

/// An entry of the options.
#[derive(Clone, Copy)]
enum Choice {
    Channels,
    Guide,
    Search,
    Sound,
    Subtitles,
    Stretch,
    Favourite,
    Settings,
}

/// How to reach the receiver.
struct Connection {
    /// A name or number, with a port if the web interface is not on port 80.
    address: String,
    user: String,
    password: String,
    stream_port: u16,
}

impl Connection {
    fn saved(config: &Config, password: String) -> Self {
        Self {
            address: config.address.clone(),
            user: config.user.clone(),
            password,
            stream_port: config.stream_port,
        }
    }

    fn client(&self) -> Client {
        Client::new(&self.address)
            .with_login(&self.user, &self.password)
            .with_stream_port(self.stream_port)
    }

    fn account(&self) -> Account {
        Account {
            address: self.address.clone(),
            user: self.user.clone(),
        }
    }
}

struct App {
    window: MainWindow,
    control: Control,
    audio: Option<AudioOutput>,
    config: RefCell<Config>,
    client: RefCell<Option<Client>>,
    /// The receiver's password, as last used or found in the password store.
    password: RefCell<String>,
    /// Whether the first setup is still going on.
    first_setup: Cell<bool>,
    /// Counts connections tried, so that late answers can be told apart.
    attempt: Cell<u32>,
    /// The favourites, then the receiver's bouquets.
    bouquets: RefCell<Vec<Bouquet>>,
    bouquet: Cell<usize>,
    /// Current and following programmes by channel.
    events: RefCell<HashMap<String, Vec<Event>>>,
    /// What the grid shows, and when it was first loaded.
    programmes: RefCell<(Programmes, Instant)>,
    grid: Cell<Option<View>>,
    /// Bouquet and channel being watched.
    playing: Cell<Option<Place>>,
    /// Whether the channel has to wait until the interface can be seen.
    hidden: Cell<bool>,
    /// Channels in the open search.
    results: RefCell<Vec<Place>>,
    /// What the open menu offers.
    menu: RefCell<Menu>,
    banner_until: Cell<Option<Instant>>,
    notice: RefCell<Option<(String, Instant)>>,
}

/// Runs `work` on its own thread and `done` with the result on the interface
/// thread.
fn background<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
    done: impl FnOnce(&Rc<App>, T) + Send + 'static,
) {
    std::thread::spawn(move || {
        let result = work();
        in_window(move |app| done(app, result));
    });
}

/// Runs `action` in the window's thread, from any other.
fn in_window(action: impl FnOnce(&Rc<App>) + Send + 'static) {
    // Fails only when the application is closing.
    let _ = slint::invoke_from_event_loop(move || {
        let app = APP.with_borrow(Clone::clone);
        if let Some(app) = app {
            action(&app);
        }
    });
}

impl App {
    /// Opens the page for the receiver's address and login, and looks for
    /// receivers.
    fn open_receiver_page(&self) {
        {
            let config = self.config.borrow();
            let w = &self.window;
            w.set_address(config.address.as_str().into());
            w.set_user(config.user.as_str().into());
            w.set_password(self.password.borrow().as_str().into());
            w.set_stream_port(config.stream_port.to_string().into());
            w.set_more_options(
                !config.user.is_empty()
                    || config.has_password
                    || config.stream_port != bolt_enigma2::STREAM_PORT,
            );
            w.set_connect_error("".into());
            w.set_settings_open(false);
            w.set_setup_page(SetupPage::Receiver);
        }
        self.find_receivers();
    }

    fn find_receivers(&self) {
        if self.window.get_searching() {
            return;
        }
        self.window.set_searching(true);
        let rows = Rc::new(VecModel::<FoundRow>::default());
        self.window.set_found(ModelRc::from(rows));
        background(
            || bolt_enigma2::discover(|receiver| in_window(move |app| app.show_found(receiver))),
            |app, ()| app.window.set_searching(false),
        );
    }

    fn show_found(&self, receiver: bolt_enigma2::Found) {
        let rows = self.window.get_found();
        let Some(rows) = rows.as_any().downcast_ref::<VecModel<FoundRow>>() else {
            return;
        };
        rows.push(FoundRow {
            name: receiver
                .name
                .as_deref()
                .unwrap_or("Receiver with a password")
                .into(),
            address: receiver.address.into(),
            locked: receiver.name.is_none(),
        });
    }

    /// Connects as the receiver page says.
    fn connect_from_page(&self) {
        let w = &self.window;
        let Ok(stream_port @ 1..) = w.get_stream_port().trim().parse() else {
            w.set_connect_error("The stream port is a number up to 65535, usually 8001.".into());
            return;
        };
        self.connect(Connection {
            address: w.get_address().trim().to_owned(),
            user: w.get_user().trim().to_owned(),
            password: w.get_password().into(),
            stream_port,
        });
    }

    fn connect(&self, connection: Connection) {
        if connection.address.is_empty() || self.window.get_connecting() {
            return;
        }
        self.window.set_connecting(true);
        self.window.set_connect_error("".into());
        let attempt = self.attempt.get() + 1;
        self.attempt.set(attempt);
        let client = connection.client();
        background(
            {
                let client = client.clone();
                move || {
                    let name = client.device()?;
                    client.check_streams()?;
                    Ok((name, client.bouquets()?))
                }
            },
            move |app, result: Result<_, bolt_enigma2::Error>| {
                if app.attempt.get() != attempt {
                    return; // Cancelled.
                }
                app.window.set_connecting(false);
                let result = match result {
                    Ok((name, bouquets)) if !bouquets.is_empty() => {
                        app.connected(connection, &name, client, bouquets);
                        return;
                    }
                    result => result,
                };
                if app.window.get_setup_page() != SetupPage::Receiver {
                    app.open_receiver_page();
                }
                let problem = match result {
                    Ok(_) => "The receiver has no TV channels.".to_owned(),
                    Err(e) => app.connect_problem(&connection, &e),
                };
                app.window.set_connect_error(problem.into());
            },
        );
    }

    fn connect_problem(&self, connection: &Connection, error: &bolt_enigma2::Error) -> String {
        use bolt_enigma2::Error;
        match error {
            Error::Password { .. } => {
                self.window.set_more_options(true);
                if connection.user.is_empty() && connection.password.is_empty() {
                    "This receiver needs a user name and password.".to_owned()
                } else {
                    "The receiver did not accept this user name and password.".to_owned()
                }
            }
            Error::NotReceiver => format!(
                "Something else answers at {}, or OpenWebif is not installed on the receiver.",
                connection.address
            ),
            Error::NoStreams(port) => {
                self.window.set_more_options(true);
                format!(
                    "The receiver answers, but not on port {port}, where it should offer streams."
                )
            }
            _ => format!(
                "Nothing answers at {}. Check the address, and that the receiver is switched on.",
                connection.address
            ),
        }
    }

    /// Connects as in the last run.
    fn connect_as_saved(&self) {
        let saved = Connection::saved(&self.config.borrow(), String::new());
        if !self.config.borrow().has_password {
            self.connect(saved);
            return;
        }
        background(
            move || (password::load(&saved.account()), saved),
            |app, (password, saved)| match password {
                Ok(password) => {
                    *app.password.borrow_mut() = password.clone();
                    app.connect(Connection { password, ..saved });
                }
                Err(e) => {
                    eprintln!("could not get the password: {e}");
                    app.open_receiver_page();
                    app.window.set_connect_error(
                        "This device's password store did not give Bolt TV the password. \
                         Enter it again."
                            .into(),
                    );
                }
            },
        );
    }

    /// Remembers a connection that works, for the next run.
    fn keep_connection(&self, connection: Connection) {
        let account = connection.account();
        let mut config = self.config.borrow_mut();
        let previous = config.has_password.then(|| Account {
            address: config.address.clone(),
            user: config.user.clone(),
        });
        let has_password = !connection.password.is_empty();
        let known =
            previous.as_ref() == Some(&account) && *self.password.borrow() == connection.password;
        config.address = connection.address;
        config.user = connection.user;
        config.has_password = has_password;
        config.stream_port = connection.stream_port;
        config.save();
        self.password.replace(connection.password.clone());
        if known {
            return;
        }
        background(
            move || {
                if let Some(previous) = previous.filter(|p| !has_password || *p != account)
                    && let Err(e) = password::forget(&previous)
                {
                    eprintln!("could not remove the old password: {e}");
                }
                if has_password {
                    password::save(&account, &connection.password)
                } else {
                    Ok(())
                }
            },
            |app, saved| {
                if let Err(e) = saved {
                    eprintln!("could not save the password: {e}");
                    app.notify_for(
                        "The password could not be saved in this device's password store. \
                         You will need to enter it again next time."
                            .into(),
                        Duration::from_secs(8),
                    );
                }
            },
        );
    }

    /// Leaves the receiver page without changing anything.
    fn cancel_connect(&self) {
        if !self.window.get_connected() {
            return; // There is nothing to go back to.
        }
        self.attempt.set(self.attempt.get() + 1);
        self.window.set_connecting(false);
        self.window.set_setup_page(self.page_after_receiver());
        self.window.invoke_focus_keys();
    }

    fn page_after_receiver(&self) -> SetupPage {
        if self.first_setup.get() {
            SetupPage::Languages
        } else {
            SetupPage::None
        }
    }

    fn finish_setup(&self) {
        self.first_setup.set(false);
        self.window.set_setup_page(SetupPage::None);
        self.window.invoke_focus_keys();
    }

    fn connected(
        &self,
        connection: Connection,
        name: &str,
        client: Client,
        mut bouquets: Vec<Bouquet>,
    ) {
        self.window
            .set_receiver(format!("{name} at {}", connection.address).into());
        self.keep_connection(connection);
        // Nothing from a previous receiver may stay.
        if self.client.replace(Some(client)).is_some() {
            self.control.stop();
            self.playing.set(None);
            self.events.borrow_mut().clear();
            *self.programmes.borrow_mut() = (Programmes::default(), Instant::now());
            self.close_grid();
            self.window.set_guide_open(false);
            self.window.set_menu_open(false);
            self.window.set_search_open(false);
        }
        self.window.set_setup_page(self.page_after_receiver());
        // Channels are often listed in more than one bouquet.
        let distinct: std::collections::HashSet<&str> = bouquets
            .iter()
            .flat_map(|b| &b.channels)
            .map(|c| c.reference.as_str())
            .collect();
        let totals = format!("{} channels", distinct.len());
        self.window.set_totals(totals.into());
        let favourites = channels::favourites(&bouquets, &self.config.borrow().favourites);
        let start = if favourites.channels.is_empty() {
            FAVOURITES + 1
        } else {
            FAVOURITES
        };
        bouquets.insert(FAVOURITES, favourites);
        let place = channels::locate(&bouquets, &self.config.borrow().channel, FAVOURITES);
        *self.bouquets.borrow_mut() = bouquets;
        self.window.set_connected(true);
        self.window.set_panel(true);
        self.window.invoke_focus_keys();
        let (bouquet, channel) = place.unwrap_or((start, 0));
        self.show_bouquet(bouquet, channel);
        if place.is_some() {
            self.tune(channel);
        }
    }

    fn show_bouquet(&self, bouquet: usize, selected: usize) {
        self.bouquet.set(bouquet);
        self.show_channels();
        self.window.set_selected(selected as i32);
        self.window.invoke_reveal();
        self.refresh_events();
    }

    fn show_channels(&self) {
        let bouquets = self.bouquets.borrow();
        let Some(bouquet) = bouquets.get(self.bouquet.get()) else {
            return;
        };
        let events = self.events.borrow();
        let config = self.config.borrow();
        let now = Local::now().timestamp();
        let rows: Vec<ChannelRow> = bouquet
            .channels
            .iter()
            .enumerate()
            .map(|(index, channel)| {
                let (current, next) = now_next(events.get(&channel.reference), now);
                ChannelRow {
                    number: index as i32 + 1,
                    name: channel.name.as_str().into(),
                    now: current.map_or("", |e| &e.title).into(),
                    next: next.map_or("", |e| &e.title).into(),
                    progress: current.map_or(0.0, |e| progress(e, now)),
                    favourite: config.favourites.contains(&channel.reference),
                }
            })
            .collect();
        self.window.set_bouquet(bouquet.name.as_str().into());
        self.window.set_channels(ModelRc::new(VecModel::from(rows)));
    }

    fn refresh_events(&self) {
        let Some(client) = self.client.borrow().clone() else {
            return;
        };
        let wanted = self.bouquet.get();
        let sources = channels::sources(&self.bouquets.borrow(), wanted);
        if sources.is_empty() {
            return;
        }
        background(
            move || {
                let mut events = Vec::new();
                for reference in &sources {
                    events.extend(client.now_next(reference)?);
                }
                Ok::<_, bolt_enigma2::Error>(events)
            },
            move |app, result| match result {
                Ok(events) => {
                    // The grid lacks some channels that this has.
                    app.programmes.borrow_mut().0.add(events.iter().cloned());
                    let mut by_channel: HashMap<String, Vec<Event>> = HashMap::new();
                    for event in events {
                        by_channel
                            .entry(event.channel.clone())
                            .or_default()
                            .push(event);
                    }
                    app.events.borrow_mut().extend(by_channel);
                    if app.bouquet.get() == wanted {
                        app.show_channels();
                    }
                    app.show_grid();
                    app.show_playing();
                }
                // The channel list still works without programme names.
                Err(e) => eprintln!("could not load programmes: {e}"),
            },
        );
    }

    fn tune(&self, index: usize) {
        self.tune_to(self.bouquet.get(), index);
    }

    fn tune_to(&self, bouquet: usize, index: usize) {
        let Some(client) = self.client.borrow().clone() else {
            return;
        };
        let Some(channel) = self
            .bouquets
            .borrow()
            .get(bouquet)
            .and_then(|b| b.channels.get(index))
            .map(|channel| channel.reference.clone())
        else {
            return;
        };
        self.window.set_panel(false);
        self.window.set_guide_open(false);
        self.close_grid();
        if self.playing.get() == Some((bouquet, index)) {
            return;
        }
        self.playing.set(Some((bouquet, index)));
        self.window.set_menu_open(false);
        self.start_channel(client, channel.clone());
        self.config.borrow_mut().channel = channel;
        self.config.borrow().save();
        self.banner_until.set(Some(Instant::now() + BANNER_TIME));
        self.show_playing();
    }

    fn start_channel(&self, client: Client, channel: String) {
        if self.hidden.get() {
            return;
        }
        let sound = self.sound_choice(&channel);
        let subtitle = self.subtitle_choice(&channel);
        self.control.tune(client, channel, sound, subtitle);
    }

    fn set_shown(&self, shown: bool) {
        if self.hidden.replace(!shown) != shown {
            return;
        }
        if let Some(audio) = &self.audio {
            audio.set_needed(shown);
        }
        if !shown {
            self.control.stop();
        } else if let (Some(client), Some(channel)) =
            (self.client.borrow().clone(), self.playing_reference())
        {
            self.start_channel(client, channel);
        }
    }

    /// Follows pictures that the decoder shows by itself. The interface then
    /// has a hole for them, and only draws when something changes.
    fn follow_video(&self) {
        let Some(viewer) = self.control.viewer() else {
            return;
        };
        match viewer.output() {
            Output::Nothing => {}
            Output::Viewer => {
                if self.window.get_video_behind() {
                    self.window.set_video_behind(false);
                    self.window.window().request_redraw();
                }
            }
            Output::Screen(aspect) => {
                self.window.set_video_behind(true);
                self.set_aspect(aspect);
                if let Some(content) = viewer.subtitle() {
                    self.show_subtitle(content.as_deref());
                }
            }
        }
    }

    fn set_aspect(&self, aspect: Option<f32>) {
        let aspect = aspect.unwrap_or(16.0 / 9.0);
        self.window.set_aspect(aspect.clamp(1.0, 3.0));
    }

    fn zap(&self, step: isize) {
        let Some((bouquet, index)) = self.playing.get() else {
            return;
        };
        let count = self
            .bouquets
            .borrow()
            .get(bouquet)
            .map_or(0, |b| b.channels.len());
        if count == 0 {
            return;
        }
        let index = wrap(index, step, count);
        self.tune_to(bouquet, index);
        if self.bouquet.get() == bouquet {
            self.window.set_selected(index as i32);
            self.window.invoke_reveal();
        }
    }

    /// Adds a channel in the list to the favourites, or removes it. A negative
    /// `index` means the channel being watched.
    fn toggle_favourite(&self, index: i32) {
        let place = match usize::try_from(index) {
            Ok(index) => Some((self.bouquet.get(), index)),
            Err(_) => self.playing.get(),
        };
        let Some(channel) = place.and_then(|(bouquet, index)| {
            let bouquets = self.bouquets.borrow();
            bouquets.get(bouquet)?.channels.get(index).cloned()
        }) else {
            return;
        };
        let playing = self.playing_reference();
        let added = {
            let mut config = self.config.borrow_mut();
            let before = config.favourites.len();
            config.favourites.retain(|f| *f != channel.reference);
            let added = config.favourites.len() == before;
            if added {
                config.favourites.push(channel.reference);
            }
            config.save();
            added
        };
        {
            let mut bouquets = self.bouquets.borrow_mut();
            let favourites = channels::favourites(
                &bouquets[FAVOURITES + 1..],
                &self.config.borrow().favourites,
            );
            bouquets[FAVOURITES] = favourites;
            // The channel being watched may have moved within the favourites, or
            // left them.
            if let (Some((bouquet, _)), Some(playing)) = (self.playing.get(), playing) {
                self.playing
                    .set(channels::locate(&bouquets, &playing, bouquet));
            }
        }
        self.programmes.borrow_mut().0.changed(FAVOURITES);
        self.show_channels();
        self.show_grid();
        let count = self.window.get_channels().row_count() as i32;
        let selected = self.window.get_selected().min(count - 1).max(0);
        self.window.set_selected(selected);
        let change = if added { "added to" } else { "removed from" };
        self.notify(format!("{} {change} favourites", channel.name));
    }

    fn search(&self, query: &str) {
        let bouquets = self.bouquets.borrow();
        let config = self.config.borrow();
        let mut results = channels::search(&bouquets, query);
        results.truncate(MOST_RESULTS);
        let rows: Vec<ResultRow> = results
            .iter()
            .map(|&(b, c)| {
                let channel = &bouquets[b].channels[c];
                ResultRow {
                    name: channel.name.as_str().into(),
                    bouquet: bouquets[b].name.as_str().into(),
                    favourite: config.favourites.contains(&channel.reference),
                }
            })
            .collect();
        self.window.set_results(ModelRc::new(VecModel::from(rows)));
        self.window.set_result_selected(0);
        *self.results.borrow_mut() = results;
    }

    /// Watches a channel from the search, and shows the bouquet it is in.
    fn choose_result(&self, index: i32) {
        let place = usize::try_from(index)
            .ok()
            .and_then(|i| self.results.borrow().get(i).copied());
        if let Some((bouquet, channel)) = place {
            self.window.set_search_open(false);
            self.show_bouquet(bouquet, channel);
            self.tune_to(bouquet, channel);
        }
    }

    fn change_bouquet(&self, step: isize) {
        let count = self.bouquets.borrow().len();
        if count == 0 {
            return;
        }
        let bouquet = wrap(self.bouquet.get(), step, count);
        let selected = match self.playing.get() {
            Some((b, index)) if b == bouquet => index,
            _ => 0,
        };
        self.show_bouquet(bouquet, selected);
    }

    fn show_playing(&self) {
        let Some((bouquet, index)) = self.playing.get() else {
            return;
        };
        let bouquets = self.bouquets.borrow();
        let Some(channel) = bouquets.get(bouquet).and_then(|b| b.channels.get(index)) else {
            return;
        };
        let now = Local::now().timestamp();
        let events = self.events.borrow();
        let (current, next) = now_next(events.get(&channel.reference), now);
        let describe = |e: &Event| format!("{}  {}", clock_time(e.start), e.title);
        let w = &self.window;
        w.set_playing_name(channel.name.as_str().into());
        w.set_playing_now(current.map(describe).unwrap_or_default().into());
        w.set_playing_next(next.map(describe).unwrap_or_default().into());
        w.set_playing_progress(current.map_or(0.0, |e| progress(e, now)));
    }

    /// Opens the guide for a channel in the list, or the one being watched if
    /// `index` is negative.
    fn open_guide(&self, index: i32) {
        let place = match usize::try_from(index) {
            Ok(index) => Some((self.bouquet.get(), index)),
            Err(_) => self.playing.get(),
        };
        let (Some((bouquet, index)), Some(client)) = (place, self.client.borrow().clone()) else {
            return;
        };
        let bouquets = self.bouquets.borrow();
        let Some(channel) = bouquets.get(bouquet).and_then(|b| b.channels.get(index)) else {
            return;
        };
        let reference = channel.reference.clone();
        self.window.set_guide_title(channel.name.as_str().into());
        self.window.set_guide(ModelRc::default());
        self.window.set_guide_open(true);
        let title = channel.name.clone();
        background(
            move || client.guide(&reference),
            move |app, result| {
                if app.window.get_guide_title() != title.as_str() {
                    return; // Another channel was opened meanwhile.
                }
                match result {
                    Ok(events) => {
                        let rows: Vec<GuideRow> = events.iter().map(guide_row).collect();
                        app.window.set_guide(ModelRc::new(VecModel::from(rows)));
                    }
                    Err(e) => app.notify(e.to_string()),
                }
            },
        );
    }

    /// Opens the grid at the bouquet in the channel list, or at the channel being
    /// watched if the list is closed.
    fn open_grid(&self) {
        let (bouquet, row) = match self.playing.get() {
            Some(place) if !self.window.get_panel() => place,
            _ => (
                self.bouquet.get(),
                self.window.get_selected().max(0) as usize,
            ),
        };
        {
            let mut programmes = self.programmes.borrow_mut();
            if programmes.1.elapsed() > GRID_FRESH {
                *programmes = (Programmes::default(), Instant::now());
            }
        }
        let now = Local::now().timestamp();
        self.grid.set(Some(View::new(row, self.grid_span(), now)));
        self.window.set_panel(false);
        self.window.set_guide_open(false);
        self.window.set_grid_open(true);
        self.show_bouquet(bouquet, row);
        self.show_grid();
        self.window.invoke_reveal_grid();
    }

    fn close_grid(&self) {
        self.grid.set(None);
        self.window.set_grid_open(false);
    }

    /// How much time fits across the window with readable titles.
    fn grid_span(&self) -> i64 {
        let window = self.window.window();
        let width = window.size().to_logical(window.scale_factor()).width;
        let half_hours = ((width - 200.0) / 200.0).round().clamp(2.0, 8.0);
        half_hours as i64 * grid::HALF_HOUR
    }

    /// Moves the selection in the open grid with `change`, which also gets the
    /// selected row's cells and the time now.
    fn move_grid(&self, change: impl FnOnce(&mut View, &[grid::Cell], i64)) {
        let Some(before) = self.grid.get() else {
            return;
        };
        let mut view = before;
        {
            let programmes = self.programmes.borrow();
            let cells = self.channel_at(view.row).map_or(Vec::new(), |channel| {
                programmes.0.row(&channel.reference, view.time())
            });
            change(&mut view, &cells, Local::now().timestamp());
        }
        let count = self.window.get_channels().row_count();
        view.row = view.row.min(count.saturating_sub(1));
        self.grid.set(Some(view));
        if view.from == before.from {
            self.show_grid_selection();
        } else {
            self.show_grid();
        }
        self.window.invoke_reveal_grid();
    }

    fn select_in_grid(&self, row: usize, cell: usize) {
        self.move_grid(|view, _, _| {
            view.row = row;
            let programmes = self.programmes.borrow();
            let start = self.channel_at(row).and_then(|channel| {
                let cells = programmes.0.row(&channel.reference, view.time());
                cells.get(cell).map(|c| c.start)
            });
            view.at = start.unwrap_or(view.at).max(view.from);
        });
    }

    fn change_grid_bouquet(&self, step: isize) {
        self.change_bouquet(step);
        self.move_grid(|view, _, _| view.row = 0);
        self.show_grid();
    }

    /// A channel of the bouquet on show.
    fn channel_at(&self, index: usize) -> Option<Channel> {
        let bouquets = self.bouquets.borrow();
        let bouquet = bouquets.get(self.bouquet.get())?;
        bouquet.channels.get(index).cloned()
    }

    fn show_grid(&self) {
        let Some(view) = self.grid.get() else {
            return;
        };
        self.load_grid(&view);
        let playing = self.playing_reference();
        let bouquets = self.bouquets.borrow();
        let Some(bouquet) = bouquets.get(self.bouquet.get()) else {
            return;
        };
        let programmes = self.programmes.borrow();
        let rows: Vec<GridRow> = bouquet
            .channels
            .iter()
            .map(|channel| {
                let cells = programmes.0.row(&channel.reference, view.time());
                let cells: Vec<GridCell> = cells.iter().map(|c| grid_cell(&view, c)).collect();
                GridRow {
                    name: channel.name.as_str().into(),
                    playing: playing.as_ref() == Some(&channel.reference),
                    cells: ModelRc::new(VecModel::from(cells)),
                }
            })
            .collect();
        let times: Vec<GridTime> = view
            .time()
            .step_by(grid::HALF_HOUR as usize)
            .map(|time| GridTime {
                place: view.place(time),
                label: clock_time(time).into(),
            })
            .collect();
        let w = &self.window;
        w.set_grid(ModelRc::new(VecModel::from(rows)));
        w.set_grid_times(ModelRc::new(VecModel::from(times)));
        w.set_grid_day(format_time(view.from, "%a %-d %b").into());
        drop(programmes);
        self.show_grid_selection();
    }

    fn show_grid_selection(&self) {
        let Some(view) = self.grid.get() else {
            return;
        };
        let w = &self.window;
        let channel = self.channel_at(view.row);
        let programmes = self.programmes.borrow();
        let cells = channel
            .as_ref()
            .map_or(Vec::new(), |c| programmes.0.row(&c.reference, view.time()));
        let index = view.selected(&cells);
        w.set_grid_row(view.row as i32);
        w.set_grid_cell(index as i32);
        w.set_grid_now(self.grid_now(&view));
        w.set_grid_channel(channel.map(|c| c.name).unwrap_or_default().into());
        let cell = cells.get(index);
        let (title, when, about) = match cell.and_then(|c| Some((c, c.event?))) {
            Some((cell, event)) => (
                event.title.clone(),
                format!(
                    "{} – {}",
                    format_time(cell.start, "%a %H:%M"),
                    clock_time(cell.end)
                ),
                about(event),
            ),
            None => (NO_INFORMATION.to_owned(), String::new(), String::new()),
        };
        w.set_grid_title(title.into());
        w.set_grid_when(when.into());
        w.set_grid_about(about.into());
    }

    /// Where the line for the present goes, or -1 when that is not on screen.
    fn grid_now(&self, view: &View) -> f32 {
        let now = Local::now().timestamp();
        if view.time().contains(&now) {
            view.place(now)
        } else {
            -1.0
        }
    }

    /// Loads what the grid shows, and the next screen after it.
    fn load_grid(&self, view: &View) {
        let Some(client) = self.client.borrow().clone() else {
            return;
        };
        let bouquet = self.bouquet.get();
        let ahead = view.time().start..view.time().end + view.span;
        let pieces = self.programmes.borrow_mut().0.ask(bouquet, ahead);
        for piece in pieces {
            let sources = channels::sources(&self.bouquets.borrow(), bouquet);
            let client = client.clone();
            background(
                move || {
                    let mut events = Vec::new();
                    for source in &sources {
                        events.extend(client.bouquet_guide(source, piece, grid::PIECE)?);
                    }
                    Ok::<_, bolt_enigma2::Error>(events)
                },
                move |app, result| match result {
                    Ok(events) => {
                        app.programmes.borrow_mut().0.add(events);
                        app.show_grid();
                    }
                    Err(e) => {
                        app.programmes.borrow_mut().0.failed(bouquet, piece);
                        if app.grid.get().is_some() {
                            app.notify(format!("Could not load the guide: {e}"));
                        }
                    }
                },
            );
        }
    }

    fn sound_choice(&self, channel: &str) -> SoundChoice {
        let config = self.config.borrow();
        SoundChoice {
            track: config
                .channel_sound
                .get(channel)
                .map(|t| (t.pid, t.language.clone())),
            languages: config.audio_languages.clone(),
        }
    }

    fn subtitle_choice(&self, channel: &str) -> subtitle::Choice {
        let config = self.config.borrow();
        match config.channel_subtitle.get(channel) {
            Some(Some(track)) => subtitle::Choice::One(subtitle::Id {
                pid: track.pid,
                page: track.page,
                language: track.language.clone(),
            }),
            Some(None) => subtitle::Choice::Off,
            None => match &config.subtitle_language {
                Some(language) => subtitle::Choice::Language(language.clone()),
                None => subtitle::Choice::Off,
            },
        }
    }

    fn playing_reference(&self) -> Option<String> {
        let (bouquet, index) = self.playing.get()?;
        let bouquets = self.bouquets.borrow();
        let channel = bouquets.get(bouquet)?.channels.get(index)?;
        Some(channel.reference.clone())
    }

    /// Lists the sound tracks of the channel being watched.
    fn open_sound(&self) {
        let (Some(viewer), Some(reference)) = (self.control.viewer(), self.playing_reference())
        else {
            return;
        };
        let mut tracks = viewer.tracks();
        tracks.retain(|t| t.codec.is_audio());
        if tracks.is_empty() {
            self.notify("This channel has no sound tracks yet".into());
            return;
        }
        let playing = viewer.audio_track();
        let automatic = !self.config.borrow().channel_sound.contains_key(&reference);
        let rows: Vec<MenuRow> = std::iter::once(MenuRow {
            name: "Automatic".into(),
            detail: "Use the languages from Settings".into(),
            playing: false,
        })
        .chain(tracks.iter().map(|t| MenuRow {
            name: sound_name(t).into(),
            detail: sound_format(t.codec).into(),
            playing: Some(t.pid) == playing,
        }))
        .collect();
        let current = tracks.iter().position(|t| Some(t.pid) == playing);
        let selected = match current {
            Some(index) if !automatic => index as i32 + 1,
            _ => 0,
        };
        self.open_menu("Sound", rows, selected, Menu::Sound(tracks));
    }

    /// Offers everything that has no button of its own on a remote control.
    fn open_options(&self) {
        let playing = self.playing_reference();
        let favourite = playing.is_some_and(|p| self.is_favourite(&p));
        let mut entries = vec![
            (Choice::Channels, "Channels", "All channels, by bouquet"),
            (Choice::Guide, "Guide", "What is on, now and later"),
            (Choice::Search, "Search", "Find a channel by name"),
            (Choice::Sound, "Sound", "Language of this channel"),
            (Choice::Subtitles, "Subtitles", "Language, or off"),
        ];
        if self.window.get_narrow() {
            entries.push(if self.window.get_stretch() {
                (Choice::Stretch, "Original shape", "Show 4:3 as it is")
            } else {
                (Choice::Stretch, "Stretch", "Fill the screen with 4:3")
            });
        }
        let name = if favourite {
            "Remove from favourites"
        } else {
            "Add to favourites"
        };
        entries.push((Choice::Favourite, name, "The channel you are watching"));
        entries.push((
            Choice::Settings,
            "Settings",
            "Languages, playback and receiver",
        ));
        let choices = entries.iter().map(|(choice, ..)| *choice).collect();
        let rows = entries.iter().map(|(_, name, detail)| MenuRow {
            name: (*name).into(),
            detail: (*detail).into(),
            playing: false,
        });
        self.open_menu("Options", rows.collect(), 0, Menu::Options(choices));
    }

    fn is_favourite(&self, reference: &str) -> bool {
        let config = self.config.borrow();
        config.favourites.iter().any(|f| f == reference)
    }

    fn choose_option(&self, choice: Choice) {
        let w = &self.window;
        match choice {
            Choice::Channels => w.set_panel(true),
            Choice::Guide => w.invoke_open_grid(),
            Choice::Search => w.invoke_search_channels(),
            Choice::Sound => self.open_sound(),
            Choice::Subtitles => self.open_subtitles(),
            Choice::Stretch => self.toggle_stretch(),
            Choice::Favourite => w.invoke_toggle_favourite(-1),
            Choice::Settings => w.set_settings_open(true),
        }
    }

    fn open_menu(&self, title: &str, rows: Vec<MenuRow>, selected: i32, menu: Menu) {
        let w = &self.window;
        w.set_menu_title(format!("{title} on {}", w.get_playing_name()).into());
        w.set_menu(ModelRc::new(VecModel::from(rows)));
        w.set_menu_selected(selected);
        w.set_menu_open(true);
        *self.menu.borrow_mut() = menu;
    }

    /// Lists the subtitles of the channel being watched.
    fn open_subtitles(&self) {
        let (Some(viewer), Some(reference)) = (self.control.viewer(), self.playing_reference())
        else {
            return;
        };
        let tracks = viewer.tracks();
        let offered = subtitle::list(&tracks);
        if offered.is_empty() {
            self.notify("This channel has no subtitles".into());
            return;
        }
        let selected = match self.config.borrow().channel_subtitle.get(&reference) {
            None => 0,
            Some(None) => 1,
            Some(Some(_)) => {
                let chosen = subtitle::pick(&tracks, &self.subtitle_choice(&reference));
                let place = offered
                    .iter()
                    .position(|(id, ..)| chosen.first() == Some(id));
                place.map_or(0, |place| place + 2)
            }
        };
        let automatic = match &self.config.borrow().subtitle_language {
            Some(language) => format!("{}, as in Settings", languages::name(language)),
            None => "Off, as in Settings".to_owned(),
        };
        let fixed = [("Automatic", automatic), ("Off", String::new())];
        let rows = fixed
            .into_iter()
            .map(|(name, detail)| (name.to_owned(), detail))
            .chain(offered.iter().map(|(id, codec, service)| {
                let name = languages::name(&id.language).to_owned();
                (name, subtitle_format(*codec, service))
            }))
            .enumerate()
            .map(|(index, (name, detail))| MenuRow {
                name: name.into(),
                detail: detail.into(),
                playing: index == selected,
            })
            .collect();
        let ids = offered.iter().map(|(id, ..)| id.clone()).collect();
        self.open_menu("Subtitles", rows, selected as i32, Menu::Subtitles(ids));
    }

    fn choose_menu(&self, index: i32) {
        self.window.set_menu_open(false);
        let Ok(index) = usize::try_from(index) else {
            return;
        };
        let menu = self.menu.borrow();
        match &*menu {
            Menu::Options(choices) => {
                let choice = choices.get(index).copied();
                // This may open another menu.
                drop(menu);
                if let Some(choice) = choice {
                    self.choose_option(choice);
                }
            }
            Menu::Sound(tracks) => {
                self.choose_sound(index.checked_sub(1).and_then(|i| tracks.get(i)));
            }
            Menu::Subtitles(ids) => {
                self.choose_subtitle(index, index.checked_sub(2).and_then(|i| ids.get(i)));
            }
        }
    }

    /// Applies an entry of the subtitle list, and remembers it for the channel.
    fn choose_subtitle(&self, index: usize, id: Option<&subtitle::Id>) {
        let (Some(viewer), Some(reference)) = (self.control.viewer(), self.playing_reference())
        else {
            return;
        };
        let message = match id {
            Some(id) => format!("Subtitles: {}", languages::name(&id.language)),
            None if index == 0 => "Subtitles: automatic".to_owned(),
            None => "Subtitles off".to_owned(),
        };
        {
            let mut config = self.config.borrow_mut();
            if index == 0 {
                config.channel_subtitle.remove(&reference);
            } else {
                let track = id.map(|id| SubtitleTrack {
                    pid: id.pid,
                    page: id.page,
                    language: id.language.clone(),
                });
                config.channel_subtitle.insert(reference.clone(), track);
            }
            config.save();
        }
        viewer.set_subtitle(self.subtitle_choice(&reference));
        self.notify(message);
    }

    fn show_subtitle(&self, content: Option<&Content>) {
        let w = &self.window;
        let (mut picture, mut lines) = (slint::Image::default(), Vec::new());
        match content {
            Some(Content::Picture(b)) => {
                let pixels = slint::SharedPixelBuffer::clone_from_slice(&b.rgba, b.width, b.height);
                picture = slint::Image::from_rgba8(pixels);
                w.set_subtitle_place(SubtitlePlace {
                    left: b.left,
                    top: b.top,
                    across: b.across,
                    down: b.down,
                });
            }
            Some(Content::Text(text)) => {
                w.set_subtitle_top(text.top);
                lines.extend(text.lines.iter().map(|spans| {
                    let spans: Vec<SubtitleSpan> = spans
                        .iter()
                        .map(|span| SubtitleSpan {
                            text: span.text.as_str().into(),
                            colour: slint::Color::from_rgb_u8(
                                span.rgb[0],
                                span.rgb[1],
                                span.rgb[2],
                            ),
                        })
                        .collect();
                    SubtitleLine {
                        spans: ModelRc::new(VecModel::from(spans)),
                    }
                }));
            }
            None => {}
        }
        w.set_subtitle_picture(picture);
        w.set_subtitle_lines(ModelRc::new(VecModel::from(lines)));
    }

    /// Applies an entry of the sound list, and remembers it for the channel.
    fn choose_sound(&self, track: Option<&Track>) {
        let (Some(viewer), Some(reference)) = (self.control.viewer(), self.playing_reference())
        else {
            return;
        };
        let message = match track {
            Some(t) => format!("Sound: {}", sound_name(t)),
            None => "Sound: automatic".to_owned(),
        };
        {
            let mut config = self.config.borrow_mut();
            match track {
                Some(t) => {
                    let choice = SoundTrack {
                        pid: t.pid,
                        language: t.language.clone(),
                    };
                    config.channel_sound.insert(reference.clone(), choice);
                }
                None => {
                    config.channel_sound.remove(&reference);
                }
            }
            config.save();
        }
        viewer.set_sound(self.sound_choice(&reference));
        self.notify(message);
    }

    fn change_volume(&self, step: f32) {
        let volume = (self.config.borrow().volume + step).clamp(0.0, 1.0);
        self.config.borrow_mut().volume = volume;
        if let Some(audio) = &self.audio {
            audio.queue().set_volume(volume);
        }
        self.config.borrow().save();
        self.notify(format!("Volume {:.0}%", volume * 100.0));
    }

    fn show_settings(&self) {
        let config = self.config.borrow();
        let w = &self.window;
        w.set_languages(ModelRc::new(VecModel::from(languages::choices(
            "No preference",
        ))));
        w.set_subtitle_languages(ModelRc::new(VecModel::from(languages::choices("Off"))));
        w.set_subtitle_language(languages::index_of(config.subtitle_language.as_ref()));
        w.set_first_language(languages::index_of(config.audio_languages.first()));
        w.set_second_language(languages::index_of(config.audio_languages.get(1)));
        w.set_free_tuner(config.free_tuner);
        w.set_graphics_card(config.graphics_card);
        w.set_stretch(config.stretch);
    }

    fn apply_settings(&self) {
        let w = &self.window;
        let chosen: Vec<String> = [w.get_first_language(), w.get_second_language()]
            .into_iter()
            .filter_map(languages::code_at)
            .collect();
        self.control.set_free_tuner(w.get_free_tuner());
        bolt_media::gpu::allow(w.get_graphics_card());
        {
            let mut config = self.config.borrow_mut();
            config.audio_languages = chosen;
            config.subtitle_language = languages::code_at(w.get_subtitle_language());
            config.free_tuner = w.get_free_tuner();
            config.graphics_card = w.get_graphics_card();
            config.stretch = w.get_stretch();
            config.save();
        }
        if let (Some(viewer), Some(reference)) = (self.control.viewer(), self.playing_reference()) {
            viewer.set_sound(self.sound_choice(&reference));
            viewer.set_subtitle(self.subtitle_choice(&reference));
        }
    }

    /// Switches 4:3 pictures between their own shape and the full width.
    fn toggle_stretch(&self) {
        let w = &self.window;
        if !w.get_narrow() {
            self.notify("This picture is already widescreen".into());
            return;
        }
        let stretch = !w.get_stretch();
        w.set_stretch(stretch);
        {
            let mut config = self.config.borrow_mut();
            config.stretch = stretch;
            config.save();
        }
        let text = if stretch {
            "4:3 picture stretched"
        } else {
            "4:3 picture in its original shape"
        };
        self.notify(text.into());
    }

    fn notify(&self, text: String) {
        self.notify_for(text, Duration::from_secs(2));
    }

    fn notify_for(&self, text: String, time: Duration) {
        *self.notice.borrow_mut() = Some((text, Instant::now() + time));
        self.update();
    }

    /// Refreshes the parts of the interface that change with time.
    fn update(&self) {
        let now = Instant::now();
        self.window
            .set_clock(Local::now().format("%H:%M").to_string().into());
        self.window
            .set_banner(self.banner_until.get().is_some_and(|until| now < until));
        if let Some(view) = self.grid.get() {
            self.window.set_grid_now(self.grid_now(&view));
        }
        self.notice.borrow_mut().take_if(|(_, until)| now >= *until);
        let text = match &*self.notice.borrow() {
            Some((text, _)) => text.clone(),
            None => match self.control.viewer().map(|v| v.status()) {
                Some(Status::Connecting) => "Tuning…".to_owned(),
                Some(Status::Problem(text)) => text,
                Some(Status::Playing) | None => String::new(),
            },
        };
        self.window.set_status(text.into());
    }
}

fn sound_name(track: &Track) -> &str {
    track
        .language
        .as_deref()
        .map_or("Unknown language", languages::name)
}

fn sound_format(codec: Codec) -> &'static str {
    match codec {
        Codec::Ac3 => "Dolby Digital",
        Codec::Eac3 => "Dolby Digital Plus",
        Codec::AacAdts | Codec::AacLatm => "AAC",
        _ => "MPEG",
    }
}

fn subtitle_format(codec: Codec, service: &subtitle::Service) -> String {
    let mut text = match codec {
        Codec::Teletext => format!("Teletext page {:x}", service.page),
        _ => "DVB".to_owned(),
    };
    if service.hard_of_hearing {
        text += ", for the hard of hearing";
    }
    text
}

fn wrap(index: usize, step: isize, count: usize) -> usize {
    (index as isize + step).rem_euclid(count as isize) as usize
}

fn now_next(events: Option<&Vec<Event>>, now: i64) -> (Option<&Event>, Option<&Event>) {
    let events = events.map_or(&[][..], Vec::as_slice);
    let current = events.iter().find(|e| e.start <= now && now < e.end());
    let next = events
        .iter()
        .filter(|e| e.start > now)
        .min_by_key(|e| e.start);
    (current, next)
}

fn progress(event: &Event, now: i64) -> f32 {
    ((now - event.start) as f32 / event.duration.max(1) as f32).clamp(0.0, 1.0)
}

fn clock_time(timestamp: i64) -> String {
    format_time(timestamp, "%H:%M")
}

fn format_time(timestamp: i64, format: &str) -> String {
    match Local.timestamp_opt(timestamp, 0).earliest() {
        Some(time) => time.format(format).to_string(),
        None => String::new(),
    }
}

/// The short and long description of a programme together.
fn about(event: &Event) -> String {
    let (summary, description) = (&event.summary, &event.description);
    if summary.is_empty() || description.starts_with(summary.as_str()) {
        description.clone()
    } else if description.is_empty() {
        summary.clone()
    } else {
        format!("{summary}\n{description}")
    }
}

fn grid_cell(view: &View, cell: &grid::Cell) -> GridCell {
    let left = view.place(cell.start);
    let width = view.place(cell.end) - left;
    // Short gaps between programmes need no explanation.
    let gap = if width > 0.3 { NO_INFORMATION } else { "" };
    GridCell {
        left,
        width,
        title: cell.event.map_or(gap, |e| &e.title).into(),
        known: cell.event.is_some(),
    }
}

fn guide_row(event: &Event) -> GuideRow {
    let time = format_time(event.start, "%a %H:%M");
    let summary = if event.summary.is_empty() {
        &event.description
    } else {
        &event.summary
    };
    GuideRow {
        time: time.into(),
        title: event.title.as_str().into(),
        summary: summary.as_str().into(),
    }
}

/// Knows how long a picture takes from being drawn to being seen.
struct Pace {
    last: Option<Instant>,
    /// Time from one refresh of the screen to the next.
    refresh: Duration,
}

impl Pace {
    /// Android holds finished pictures back for this many refreshes. Without
    /// allowing for that, the sound comes early.
    const HELD: u32 = if cfg!(target_os = "android") { 3 } else { 0 };

    fn new() -> Self {
        Self {
            last: None,
            refresh: Duration::from_secs(1) / 60,
        }
    }

    /// When a picture drawn at `now` will be seen. Expects one call for each
    /// refresh while a channel plays.
    fn seen(&mut self, now: Instant) -> Instant {
        let step = self.last.map(|last| now.duration_since(last));
        self.last = Some(now);
        // Anything else is a pause or a hiccup.
        if let Some(step) = step
            && (Duration::from_millis(4)..Duration::from_millis(45)).contains(&step)
        {
            self.refresh = (self.refresh * 31 + step) / 32;
        }
        now + self.refresh * Self::HELD
    }
}

/// Draws the due picture just before the interface is drawn.
fn attach_video(app: &Rc<App>) -> Result<(), slint::SetRenderingNotifierError> {
    let weak = Rc::downgrade(app);
    let mut surface = None;
    let mut pace = Pace::new();
    app.window
        .window()
        .set_rendering_notifier(move |state, api| {
            let Some(app) = weak.upgrade() else {
                return;
            };
            match (state, api) {
                (
                    slint::RenderingState::RenderingSetup,
                    slint::GraphicsAPI::WGPU30 { device, queue, .. },
                ) => surface = Some(VideoSurface::new(device, queue)),
                (slint::RenderingState::BeforeRendering, _) => {
                    let seen = pace.seen(Instant::now());
                    let viewer = app.control.viewer();
                    let picture = viewer.as_ref().and_then(|v| v.picture(seen));
                    if let Some(content) = viewer.and_then(|v| v.subtitle()) {
                        app.show_subtitle(content.as_deref());
                    }
                    if let (Some(surface), Some(picture)) = (&mut surface, picture) {
                        if let Some(image) = surface.draw(&picture) {
                            app.window.set_video(image);
                        }
                        app.set_aspect(picture.frame.aspect);
                    }
                }
                (slint::RenderingState::AfterRendering, _) => {
                    // Keeps drawing in step with the display while watching.
                    if app.control.viewer().is_some() && !app.window.get_video_behind() {
                        app.window.window().request_redraw();
                    }
                }
                (slint::RenderingState::RenderingTeardown, _) => {
                    surface = None;
                    // The next graphics device cannot draw pictures of this one.
                    app.window.set_video(slint::Image::default());
                }
                _ => {}
            }
        })
}

/// Presses keys, separated by spaces: single characters or the names below. Two
/// numbers with a comma between them click at that place, and with an `x` resize
/// the window.
fn press_keys(window: &slint::Window, keys: &str) {
    for key in keys.split_whitespace() {
        if let Some((w, h)) = key.split_once('x')
            && let (Ok(w), Ok(h)) = (w.parse(), h.parse())
        {
            window.set_size(slint::LogicalSize::new(w, h));
            continue;
        }
        if let Some((x, y)) = key.split_once(',')
            && let (Ok(x), Ok(y)) = (x.parse(), y.parse())
        {
            let position = slint::LogicalPosition::new(x, y);
            let button = slint::platform::PointerEventButton::Left;
            window.dispatch_event(WindowEvent::PointerMoved { position });
            window.dispatch_event(WindowEvent::PointerPressed { position, button });
            window.dispatch_event(WindowEvent::PointerReleased { position, button });
            continue;
        }
        let text: slint::SharedString = match key {
            "Up" => Key::UpArrow.into(),
            "Down" => Key::DownArrow.into(),
            "Left" => Key::LeftArrow.into(),
            "Right" => Key::RightArrow.into(),
            "Enter" => Key::Return.into(),
            "Esc" => Key::Escape.into(),
            "Space" => " ".into(),
            "Tab" => Key::Tab.into(),
            "Menu" => Key::Menu.into(),
            "Home" => Key::Home.into(),
            "PageUp" => Key::PageUp.into(),
            "PageDown" => Key::PageDown.into(),
            other => other.into(),
        };
        window.dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
        window.dispatch_event(WindowEvent::KeyReleased { text });
    }
}

/// Reports playback statistics and saves a picture of the window every three
/// seconds, five times, then quits. For testing without a person watching.
/// `BOLT_SELF_TEST_KEYS` gives keys to press after each picture instead of the
/// usual steps, with a semicolon between steps.
fn start_self_test(timer: &Timer, app: &Rc<App>, folder: std::path::PathBuf) {
    let keys: Option<Vec<String>> = std::env::var("BOLT_SELF_TEST_KEYS")
        .ok()
        .map(|k| k.split(';').map(str::to_owned).collect());
    let weak = Rc::downgrade(app);
    let step = Cell::new(0);
    timer.start(TimerMode::Repeated, Duration::from_secs(3), move || {
        let Some(app) = weak.upgrade() else {
            return;
        };
        step.set(step.get() + 1);
        if let Some(viewer) = app.control.viewer() {
            println!(
                "{} {:?} {:?} sound {:?}",
                step.get(),
                viewer.status(),
                viewer.stats(),
                viewer.audio_track()
            );
        }
        match app.window.window().take_snapshot() {
            Ok(image) => {
                let (w, h) = (image.width(), image.height());
                let mut data = format!(
                    "P7\nWIDTH {w}\nHEIGHT {h}\nDEPTH 4\nMAXVAL 255\nTUPLTYPE RGB_ALPHA\nENDHDR\n"
                )
                .into_bytes();
                data.extend_from_slice(image.as_bytes());
                let path = folder.join(format!("{}.pam", step.get()));
                if let Err(e) = std::fs::write(path, data) {
                    println!("could not save the picture: {e}");
                }
            }
            Err(e) => println!("could not take a picture: {e}"),
        }
        if let Some(keys) = &keys {
            match keys.get(step.get() - 1) {
                Some(keys) => press_keys(app.window.window(), keys),
                // Fails only when already quitting.
                None => drop(slint::quit_event_loop()),
            }
            return;
        }
        match step.get() {
            1 => app.open_sound(),
            2 => {
                app.choose_menu(2);
                app.window.set_panel(true);
            }
            3 => {
                app.toggle_stretch();
                app.open_guide(-1);
            }
            4 => app.window.set_settings_open(true),
            5 => {
                // Fails only when already quitting.
                let _ = slint::quit_event_loop();
            }
            _ => {}
        }
    });
}

/// Makes the interface draw all it has, as the logo in front is about to go.
pub fn uncover() {
    APP.with_borrow(|app| {
        if let Some(app) = app {
            // Otherwise the picture could disappear for a moment.
            app.follow_video();
            app.window.set_covered(false);
        }
    });
}

/// Whether the logo is all there is to show: no picture yet, and no page.
pub fn is_starting() -> bool {
    APP.with_borrow(|app| {
        app.as_ref().is_none_or(|app| {
            let w = &app.window;
            let picture = w.get_video_behind() || w.get_video().size().width > 0;
            w.get_covered() && !picture && w.get_setup_page() == SetupPage::None
        })
    })
}

/// A text after a key has been pressed.
fn typed(text: &str, key: &str) -> String {
    let mut text = text.to_owned();
    if key == slint::SharedString::from(Key::Backspace).as_str() {
        text.pop();
    } else {
        // Keys that write nothing are in the area for private use.
        let writes = |c: &char| !c.is_control() && !('\u{e000}'..='\u{f8ff}').contains(c);
        text.extend(key.chars().filter(writes));
    }
    text
}

/// Hides a password, except for the letter typed last.
fn masked(text: &str) -> String {
    let count = text.chars().count();
    let last = text.chars().last();
    "•".repeat(count.saturating_sub(1)) + &last.map(String::from).unwrap_or_default()
}

/// Runs the application until it is closed. On Android, a platform for the
/// interface and a folder for the settings have to be set before.
pub fn run() -> Result<(), Box<dyn std::error::Error>> {
    #[cfg(not(target_os = "android"))]
    slint::BackendSelector::new()
        .require_wgpu_30(slint::wgpu_30::WGPUConfiguration::default())
        .select()?;

    let mut config = Config::load();
    if let Some(address) = std::env::args().nth(1) {
        config.address = address;
    }
    let audio = AudioOutput::open()
        .inspect_err(|e| eprintln!("playing without sound: {e}"))
        .ok();
    if let Some(audio) = &audio {
        audio.queue().set_volume(config.volume);
    }
    bolt_media::gpu::allow(config.graphics_card);
    let window = MainWindow::new()?;
    window.set_television(
        TELEVISION.load(Ordering::Relaxed) || std::env::var_os("BOLT_TELEVISION").is_some(),
    );

    window.set_covered(cfg!(target_os = "android"));

    let app = Rc::new(App {
        control: Control::new(audio.as_ref().map(AudioOutput::queue), config.free_tuner),
        window,
        audio,
        config: RefCell::new(config),
        client: RefCell::default(),
        first_setup: Cell::new(false),
        attempt: Cell::new(0),
        bouquets: RefCell::default(),
        bouquet: Cell::new(0),
        events: RefCell::default(),
        programmes: RefCell::new((Programmes::default(), Instant::now())),
        grid: Cell::new(None),
        playing: Cell::new(None),
        hidden: Cell::new(false),
        results: RefCell::default(),
        menu: RefCell::new(Menu::Sound(Vec::new())),
        banner_until: Cell::new(None),
        notice: RefCell::default(),
        password: RefCell::default(),
    });
    APP.set(Some(app.clone()));
    app.show_settings();
    attach_video(&app)?;

    let weak = Rc::downgrade(&app);
    let with = move |action: &dyn Fn(&App)| {
        if let Some(app) = weak.upgrade() {
            action(&app);
        }
    };
    let w = &app.window;
    w.on_connect({
        let with = with.clone();
        move || with(&|app| app.connect_from_page())
    });
    w.on_cancel_connect({
        let with = with.clone();
        move || with(&|app| app.cancel_connect())
    });
    w.on_find_receivers({
        let with = with.clone();
        move || with(&|app| app.find_receivers())
    });
    w.on_change_receiver({
        let with = with.clone();
        move || with(&|app| app.open_receiver_page())
    });
    w.on_finish_setup({
        let with = with.clone();
        move || with(&|app| app.finish_setup())
    });
    w.on_tune({
        let with = with.clone();
        move |index| with(&|app| app.tune(index.max(0) as usize))
    });
    w.on_zap({
        let with = with.clone();
        move |step| with(&|app| app.zap(step as isize))
    });
    w.on_change_bouquet({
        let with = with.clone();
        move |step| with(&|app| app.change_bouquet(step as isize))
    });
    w.on_open_guide({
        let with = with.clone();
        move |index| with(&|app| app.open_guide(index))
    });
    w.on_open_grid({
        let with = with.clone();
        move || with(&|app| app.open_grid())
    });
    w.on_close_grid({
        let with = with.clone();
        move || with(&|app| app.close_grid())
    });
    w.on_grid_rows({
        let with = with.clone();
        move |step| {
            with(&|app| {
                app.move_grid(|view, _, _| view.row = view.row.saturating_add_signed(step as isize))
            })
        }
    });
    w.on_grid_later({
        let with = with.clone();
        move || with(&|app| app.move_grid(View::later))
    });
    w.on_grid_earlier({
        let with = with.clone();
        move || with(&|app| app.move_grid(View::earlier))
    });
    w.on_grid_skip({
        let with = with.clone();
        move |hours| {
            with(&|app| app.move_grid(|view, _, now| view.skip(i64::from(hours) * 3600, now)))
        }
    });
    w.on_grid_go_to_now({
        let with = with.clone();
        move || with(&|app| app.move_grid(|view, _, now| view.go_to(now)))
    });
    w.on_grid_select({
        let with = with.clone();
        move |row, cell| with(&|app| app.select_in_grid(row.max(0) as usize, cell.max(0) as usize))
    });
    w.on_grid_change_bouquet({
        let with = with.clone();
        move |step| with(&|app| app.change_grid_bouquet(step as isize))
    });
    w.on_toggle_favourite({
        let with = with.clone();
        move |index| with(&|app| app.toggle_favourite(index))
    });
    w.on_search({
        let with = with.clone();
        move |query| with(&|app| app.search(&query))
    });
    w.on_choose_result({
        let with = with.clone();
        move |index| with(&|app| app.choose_result(index))
    });
    w.on_toggle_stretch({
        let with = with.clone();
        move || with(&|app| app.toggle_stretch())
    });
    w.on_open_sound({
        let with = with.clone();
        move || with(&|app| app.open_sound())
    });
    w.on_open_subtitles({
        let with = with.clone();
        move || with(&|app| app.open_subtitles())
    });
    w.on_video_moved(|left, top, width, height| {
        MOVER.with_borrow(|mover| {
            if let Some(mover) = mover {
                mover([left, top, width, height]);
            }
        });
    });
    let remote = w.global::<Remote>();
    remote.on_typed(|text, key| typed(&text, &key).into());
    remote.on_masked(|text| masked(&text).into());
    w.on_open_options({
        let with = with.clone();
        move || with(&|app| app.open_options())
    });
    w.on_move_focus({
        let window = w.as_weak();
        move |on| {
            let window = window.clone();
            // Keys cannot be sent while one is being handled.
            Timer::single_shot(Duration::ZERO, move || {
                if let Some(window) = window.upgrade() {
                    let key = if on { Key::Tab } else { Key::Backtab };
                    let text = slint::SharedString::from(key);
                    let window = window.window();
                    window.dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
                    window.dispatch_event(WindowEvent::KeyReleased { text });
                }
            });
        }
    });
    w.on_choose_menu({
        let with = with.clone();
        move |index| with(&|app| app.choose_menu(index))
    });
    w.on_settings_changed({
        let with = with.clone();
        move || with(&|app| app.apply_settings())
    });
    w.on_change_volume({
        let with = with.clone();
        move |step| with(&|app| app.change_volume(step))
    });

    let ticker = Timer::default();
    ticker.start(TimerMode::Repeated, Duration::from_millis(250), {
        let with = with.clone();
        move || with(&|app| app.update())
    });
    let follower = Timer::default();
    if cfg!(target_os = "android") {
        follower.start(TimerMode::Repeated, Duration::from_millis(40), {
            let with = with.clone();
            move || with(&|app| app.follow_video())
        });
    }
    let refresher = Timer::default();
    refresher.start(TimerMode::Repeated, GUIDE_REFRESH, move || {
        with(&|app| app.refresh_events());
    });

    let self_test = Timer::default();
    if let Some(folder) = std::env::var_os("BOLT_SELF_TEST") {
        start_self_test(&self_test, &app, folder.into());
    }

    if app.config.borrow().address.is_empty() {
        app.first_setup.set(true);
        app.window.set_welcome(true);
        app.open_receiver_page();
    } else {
        app.connect_as_saved();
    }
    app.window.run()?;
    // Closes the stream before exit, so the receiver frees its tuner.
    APP.set(None);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn types_letters_and_deletes_them() {
        let key = |key: Key| slint::SharedString::from(key);
        assert_eq!(typed("sky", "é"), "skyé");
        assert_eq!(typed("skyé", &key(Key::Backspace)), "sky");
        assert_eq!(typed("", &key(Key::Backspace)), "");
        assert_eq!(typed("sky", &key(Key::PageUp)), "sky");
        assert_eq!(typed("sky", &key(Key::Tab)), "sky");
        assert_eq!(typed("sky", " "), "sky ");
    }

    #[test]
    fn hides_all_but_the_last_letter() {
        assert_eq!(masked(""), "");
        assert_eq!(masked("a"), "a");
        assert_eq!(masked("sécré"), "••••é");
    }

    fn event(start: i64, title: &str) -> Event {
        Event {
            channel: String::new(),
            title: title.into(),
            start,
            duration: 100,
            summary: String::new(),
            description: String::new(),
        }
    }

    #[test]
    fn finds_current_and_next_programme() {
        let events = vec![event(300, "later"), event(100, "now"), event(200, "next")];
        let titles = |now| {
            let (a, b) = now_next(Some(&events), now);
            (a.map(|e| e.title.as_str()), b.map(|e| e.title.as_str()))
        };
        assert_eq!(titles(150), (Some("now"), Some("next")));
        assert_eq!(titles(50), (None, Some("now")));
        assert_eq!(titles(350), (Some("later"), None));
        assert_eq!(now_next(None, 0), (None, None));
    }

    #[test]
    fn channel_steps_wrap_around() {
        assert_eq!(wrap(0, -1, 5), 4);
        assert_eq!(wrap(4, 1, 5), 0);
    }
}
