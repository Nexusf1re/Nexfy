//! Nexfy's Spotify core: sign-in, the librespot session, Spotify Connect
//! playback and the Web API, exported to Kotlin through UniFFI.
//!
//! Playback runs through Spirc, Spotify's Connect state machine: the phone
//! is a Connect device of the account, Spotify keeps the queue and context
//! (and autoplay after it), and other devices can see and control it.

mod auth;
#[cfg(target_os = "android")]
mod android;
mod collection;
mod equalizer;
mod lyrics;
mod media_controls;
mod offline;
mod offline_play;
mod playlist_edit;
mod pulse;
mod remote;
mod session_reads;
mod translate;
mod social;
mod sound;
mod webapi;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};

use librespot_connect::{
    ConnectConfig, LoadContextOptions, LoadRequest, LoadRequestOptions, Options, PlayingTrack, Spirc,
};
use librespot_core::authentication::Credentials;
use librespot_core::cache::Cache;
use librespot_core::config::{DeviceType, SessionConfig};
use librespot_core::session::Session;
use librespot_core::{Error as LibrespotError, SpotifyId, SpotifyUri};
use librespot_metadata::Metadata;
use librespot_metadata::audio::{AudioItem, UniqueFields};
use librespot_playback::audio_backend;
use librespot_playback::config::AudioFormat;
use librespot_playback::mixer::{Mixer, MixerConfig, VolumeGetter};
use librespot_playback::player::{Player, PlayerEvent, PlayerEventChannel, QueueTrack};
use tokio::net::TcpListener;

pub use lyrics::{Lyrics, LyricsLine, LyricsWord};
pub use translate::LyricsTranslation;
pub use webapi::{
    Album, AlbumDetail, Artist, ArtistDetail, Episode, Playlist, PlaylistDetail, Profile, RecentPlay,
    SearchResults, Show, ShowDetail, Track, TrackPage, WebApp, WebStatus,
};
use webapi::WebApi;
pub use offline::CacheInfo;
pub use remote::{Device, RemoteCommand, RemoteState};
pub use equalizer::{EqualizerPreset, EqualizerState};
pub use pulse::AudioPulse;
pub use sound::{AudioQuality, SoundSettings};

uniffi::setup_scaffolding!();

/// Flat: Kotlin sees each variant with its Display text as the message.
#[derive(Debug, thiserror::Error, uniffi::Error)]
#[uniffi(flat_error)]
pub enum CoreError {
    #[error("login: {0}")]
    Login(String),
    #[error("sessão: {0}")]
    Session(String),
    #[error("reprodução: {0}")]
    Playback(String),
    #[error("{0}")]
    Web(String),
}

fn web_error(error: anyhow::Error) -> CoreError {
    CoreError::Web(format!("{error:#}"))
}

/// Writes `path` whole or not at all: beside it first, then moved over it
/// in one step (a replacing rename, on Windows too). Android kills the app
/// whenever it likes, and a file cut mid-write read as empty: the Web API
/// sign-in, or which file each kept song plays from, gone with it. Each
/// write has its own temporary name, so two at once cannot mix.
pub(crate) fn write_whole(path: impl AsRef<std::path::Path>, bytes: impl AsRef<[u8]>) -> std::io::Result<()> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let path = path.as_ref();
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".{}-{}.tmp", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
    let temporary = path.with_file_name(name);
    let written = std::fs::write(&temporary, bytes).and_then(|()| std::fs::rename(&temporary, path));
    if written.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    written
}

/// Jam calls are undocumented: every failure is logged for checking on the phone.
fn jam_error(error: anyhow::Error) -> CoreError {
    log::warn!("jam: {error:#}");
    web_error(error)
}

/// What a sign-in still waiting ends with when a new one starts.
const LOGIN_REPLACED: &str = "substituído por um novo login";

/// Which grant a pending browser sign-in is for.
enum LoginTarget {
    Playback,
    Web(WebApp),
}

struct PendingLogin {
    target: LoginTarget,
    grant: auth::Grant,
    flow: auth::Flow,
    listener: Arc<TcpListener>,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct TrackInfo {
    pub uri: String,
    pub title: String,
    pub artists: String,
    pub album: String,
    pub cover_url: Option<String>,
    pub duration_ms: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum RepeatMode {
    Off,
    All,
    One,
}

/// A queue entry; `queued` marks songs the user added ("Na fila"), which
/// play before the rest of the context.
#[derive(Debug, Clone, uniffi::Record)]
pub struct QueueEntry {
    pub uri: String,
    pub queued: bool,
    /// Who queued it, when Spotify says (a Jam guest).
    pub added_by: Option<String>,
}

/// Spotify's queue for this device, as Spirc last reported it.
#[derive(Debug, Clone, uniffi::Record)]
pub struct QueueState {
    /// The playlist/album/… playing, if any.
    pub context_uri: Option<String>,
    pub previous: Vec<QueueEntry>,
    pub current: Option<QueueEntry>,
    pub next: Vec<QueueEntry>,
    pub shuffle: bool,
    pub repeat: RepeatMode,
}

impl Default for QueueState {
    fn default() -> Self {
        Self {
            context_uri: None,
            previous: Vec::new(),
            current: None,
            next: Vec::new(),
            shuffle: false,
            repeat: RepeatMode::Off,
        }
    }
}

#[derive(Debug, Clone, uniffi::Enum)]
pub enum CoreEvent {
    TrackChanged { track: TrackInfo },
    /// Playing from `position_ms` as of now; also sent after seeks.
    Playing { position_ms: u32 },
    Paused { position_ms: u32 },
    Loading,
    /// Playback stopped here: the context ended or another device took over.
    Stopped,
    QueueChanged { queue: QueueState },
    Error { message: String },
}

/// Implemented in Kotlin. Called from core threads, never the main thread.
#[uniffi::export(with_foreign)]
pub trait CoreListener: Send + Sync {
    fn on_event(&self, event: CoreEvent);
}

struct Connected {
    session: Session,
    player: Arc<Player>,
    spirc: Arc<Spirc>,
}

/// Software volume: Connect's volume (other devices can set it) times the
/// sound levels (ducking while another app speaks, the sleep timer's fade,
/// normalisation). The phone's own volume keys still work on top, through
/// Android's stream volume.
#[derive(Clone)]
struct NexfyMixer {
    volume: Arc<AtomicU64>,
    levels: Arc<sound::Levels>,
}

impl NexfyMixer {
    fn new(levels: Arc<sound::Levels>) -> Self {
        Self {
            volume: Arc::new(AtomicU64::new(1.0f64.to_bits())),
            levels,
        }
    }
}

impl Mixer for NexfyMixer {
    fn open(_: MixerConfig) -> Result<Self, LibrespotError> {
        Ok(Self::new(Arc::new(sound::Levels::new(true))))
    }

    fn volume(&self) -> u16 {
        (f64::from_bits(self.volume.load(Ordering::Relaxed)) * f64::from(u16::MAX)) as u16
    }

    fn set_volume(&self, volume: u16) {
        let level = f64::from(volume) / f64::from(u16::MAX);
        self.volume.store(level.to_bits(), Ordering::Relaxed);
    }

    fn get_soft_volume(&self) -> Box<dyn VolumeGetter + Send> {
        Box::new(Gain {
            volume: self.volume.clone(),
            levels: self.levels.clone(),
        })
    }
}

struct Gain {
    volume: Arc<AtomicU64>,
    levels: Arc<sound::Levels>,
}

impl VolumeGetter for Gain {
    fn attenuation_factor(&self) -> f64 {
        // Squared: Connect sliders feel linear to the ear this way.
        let volume = f64::from_bits(self.volume.load(Ordering::Relaxed));
        volume * volume * self.levels.gain()
    }
}

struct Inner {
    cache_dir: PathBuf,
    /// How this phone appears in Spotify's device list.
    device_name: String,
    pending_login: Mutex<Option<PendingLogin>>,
    /// The redirect listener of the last sign-in, while a sign-in holds it:
    /// a new one on the same port takes it over instead of finding it busy.
    login_listener: Mutex<Weak<TcpListener>>,
    /// Ends the sign-in waiting for its redirect, when a new one starts.
    login_abort: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    web: Arc<WebApi>,
    offline: offline::Offline,
    connected: Mutex<Option<Connected>>,
    /// One reconnect at a time: screens that ask together after the session
    /// drops would each start a session and a Spirc, and the player would
    /// follow only one of them.
    reconnecting: tokio::sync::Mutex<()>,
    /// A dropped session is being brought back in the background.
    healing: AtomicBool,
    /// Since when the song in this phone's player is paused.
    paused_at: Mutex<Option<std::time::Instant>>,
    queue: Mutex<QueueState>,
    /// Metadata for queue entries, fetched once per track.
    track_cache: Mutex<HashMap<String, Track>>,
    listener: Mutex<Option<Arc<dyn CoreListener>>>,
    playing: AtomicBool,
    /// A song sits in this phone's player (playing or paused), so pause,
    /// resume and seek can act on it directly, without the network.
    loaded: AtomicBool,
    levels: Arc<sound::Levels>,
    /// Runs on the player's output; the app changes it live.
    equalizer: Arc<equalizer::Equalizer>,
    pulse: Arc<pulse::Pulse>,
    /// The quality chosen; what streams also depends on [Inner::metered].
    quality: Mutex<AudioQuality>,
    /// The phone is on mobile data: Auto streams at Normal.
    metered: AtomicBool,
    /// One audio cache for every session: its size limiter knows the files.
    cache: std::sync::OnceLock<Cache>,
    /// Songs on the phone, playing with no connection.
    offline_play: Mutex<Option<Arc<offline_play::OfflinePlay>>>,
    /// The player holds a song from a session replaced without carrying it
    /// over: its stream is gone and the new Connect device ignores it, so
    /// playing it again means loading it again.
    orphaned: AtomicBool,
}

#[derive(uniffi::Object)]
pub struct NexfyCore {
    inner: Arc<Inner>,
}

#[uniffi::export(async_runtime = "tokio")]
impl NexfyCore {
    /// `cache_dir` is app-private storage; librespot keeps the reusable
    /// credential and the audio cache there. `device_name` is how the phone
    /// shows up in other Spotify apps' device lists.
    #[uniffi::constructor]
    pub fn new(cache_dir: String, device_name: String) -> Arc<Self> {
        let cache_dir = PathBuf::from(cache_dir);
        let tracks = load_track_cache(&cache_dir);
        let quality = AudioQuality::load(&cache_dir);
        Arc::new(Self {
            inner: Arc::new(Inner {
                web: Arc::new(WebApi::new(&cache_dir)),
                offline: offline::Offline::new(&cache_dir, quality),
                levels: Arc::new(sound::Levels::new(sound::load_normalize(&cache_dir))),
                equalizer: Arc::new(equalizer::Equalizer::load(&cache_dir)),
                pulse: Arc::new(pulse::Pulse::default()),
                quality: Mutex::new(quality),
                metered: AtomicBool::new(false),
                cache: std::sync::OnceLock::new(),
                offline_play: Mutex::new(None),
                orphaned: AtomicBool::new(false),
                cache_dir,
                device_name,
                pending_login: Mutex::new(None),
                login_listener: Mutex::new(Weak::new()),
                login_abort: Mutex::new(None),
                connected: Mutex::new(None),
                queue: Mutex::new(QueueState::default()),
                track_cache: Mutex::new(tracks),
                reconnecting: tokio::sync::Mutex::new(()),
                healing: AtomicBool::new(false),
                paused_at: Mutex::new(None),
                listener: Mutex::new(None),
                playing: AtomicBool::new(false),
                loaded: AtomicBool::new(false),
            }),
        })
    }

    pub fn set_listener(&self, listener: Arc<dyn CoreListener>) {
        *self.inner.listener.lock().unwrap() = Some(listener);
    }

    /// Start the playback sign-in: reserves the redirect port and returns
    /// the URL the app opens in the browser. Async so the listener binds
    /// inside Tokio.
    pub async fn begin_login(&self) -> Result<String, CoreError> {
        self.inner.begin(LoginTarget::Playback, auth::Grant::playback())
    }

    /// Wait for the browser redirect, then open the Spotify session.
    /// Returns the account's username.
    pub async fn finish_login(&self) -> Result<String, CoreError> {
        let token = self.inner.finish(|t| matches!(t, LoginTarget::Playback)).await?;
        self.inner
            .connect(Credentials::with_access_token(token.access_token), true)
            .await
    }

    // -------------------------------------------------- Web API --

    pub async fn web_status(&self) -> WebStatus {
        self.inner.web.status().await
    }

    /// Set (or clear with None) the user's own Spotify developer app.
    pub async fn set_personal_client_id(&self, client_id: Option<String>) {
        self.inner.web.set_personal_client_id(client_id).await
    }

    /// Sign one Web API app in through the browser, like [Self::begin_login].
    pub async fn begin_web_login(&self, app: WebApp) -> Result<String, CoreError> {
        let grant = self.inner.web.login_grant(app).await.map_err(web_error)?;
        self.inner.begin(LoginTarget::Web(app), grant)
    }

    pub async fn finish_web_login(&self, app: WebApp) -> Result<(), CoreError> {
        let token = self
            .inner
            .finish(|t| matches!(t, LoginTarget::Web(a) if *a == app))
            .await?;
        self.inner.web.finish_login(app, token).await;
        Ok(())
    }

    pub async fn web_sign_out(&self, app: WebApp) {
        self.inner.web.sign_out(app).await
    }

    /// The session's profile service first (no Web API quota), the Web API
    /// as the fallback. `refresh` skips the cache.
    pub async fn profile(&self, refresh: bool) -> Result<Profile, CoreError> {
        const KEY: &str = "session:profile";
        let web = &self.inner.web;
        if !refresh {
            if let Some(profile) = web.load_local::<Profile>(KEY, std::time::Duration::from_secs(86_400)) {
                return Ok(profile);
            }
        }
        let read = async {
            let session = self.inner.live_session().await?;
            let me = session.username();
            let face = session_reads::user(&session, &me).await.map_err(web_error)?;
            let product = session.get_user_attribute("type").unwrap_or_default();
            Ok::<_, CoreError>(Profile { id: me, display_name: face.name, image_url: face.image_url, product })
        };
        match read.await {
            Ok(profile) => {
                web.save_local(KEY, &profile);
                Ok(profile)
            }
            Err(error) => {
                log::info!("profile via Web API: {error}");
                web.profile(refresh).await.map_err(web_error)
            }
        }
    }

    /// The session's rootlist first (no Web API quota), with the owners'
    /// names from the profile service; the Web API as the fallback.
    pub async fn my_playlists(&self, refresh: bool) -> Result<Vec<Playlist>, CoreError> {
        const KEY: &str = "session:rootlist";
        let web = &self.inner.web;
        if !refresh {
            if let Some(fresh) = web.load_local::<Vec<Playlist>>(KEY, std::time::Duration::from_secs(600)) {
                return Ok(fresh);
            }
        }
        // Owners' names and covers make this read slow: a playlist created
        // meanwhile must not be left out of the copy kept for ten minutes.
        let since = web.changes();
        let read = async {
            let session = self.inner.live_session().await?;
            session_reads::rootlist(&session).await.map_err(web_error)
        };
        match read.await {
            Ok(mut playlists) if !playlists.is_empty() => {
                let me = self.inner.with_session(|s| s.username()).unwrap_or_default();
                let owners: Vec<String> = playlists
                    .iter()
                    .map(|p| p.owner_id.clone())
                    .filter(|owner| !owner.is_empty() && *owner != me)
                    .collect::<std::collections::HashSet<_>>()
                    .into_iter()
                    .collect();
                let names: HashMap<String, String> =
                    self.users(owners).await.into_iter().map(|face| (face.id, face.name)).collect();
                let my_name = self.profile(false).await.map(|p| p.display_name).ok();
                for playlist in &mut playlists {
                    if playlist.owner_id == me {
                        if let Some(name) = &my_name {
                            playlist.owner = name.clone();
                        }
                    } else if let Some(name) = names.get(&playlist.owner_id) {
                        playlist.owner = name.clone();
                    }
                }
                let playlists = self.fill_covers(playlists).await;
                web.save_local_since(KEY, &playlists, since);
                Ok(playlists)
            }
            other => {
                if let Err(error) = &other {
                    log::info!("playlists via Web API: {error}");
                }
                match web.my_playlists(refresh).await {
                    Ok(playlists) => Ok(playlists),
                    Err(error) => match web.load_saved::<Vec<Playlist>>(KEY, std::time::Duration::from_secs(30 * 86_400)) {
                        Some(saved) => Ok(saved),
                        None => match error.downcast::<webapi::Cut<Playlist>>() {
                            Ok(cut) => Ok(cut.0),
                            Err(error) => Err(web_error(error)),
                        },
                    },
                }
            }
        }
    }

    /// Playlists without a picture of their own (Spotify draws a mosaic the
    /// rootlist does not carry) take their first song's cover, as the
    /// playlist page does: the last copy of that page, else one small read.
    async fn fill_covers(&self, mut playlists: Vec<Playlist>) -> Vec<Playlist> {
        use futures_util::{StreamExt, stream};
        let web = &self.inner.web;
        let Ok(session) = self.inner.live_session().await else {
            return playlists;
        };
        let bare: Vec<(usize, String)> = playlists
            .iter()
            .enumerate()
            .filter(|(_, p)| p.image_url.is_none())
            .map(|(i, p)| (i, p.id.clone()))
            .collect();
        let covers: Vec<(usize, Option<String>)> = stream::iter(bare)
            .map(|(i, id)| {
                let session = session.clone();
                async move {
                    let saved = web
                        .load_saved::<PlaylistDetail>(&format!("session:playlist5:{id}"), std::time::Duration::from_secs(30 * 86_400))
                        .and_then(|detail| detail.playlist.image_url);
                    if saved.is_some() {
                        return (i, saved);
                    }
                    let first = session_reads::first_uris(&session, &id, 3).await.unwrap_or_default();
                    let cover = match first.into_iter().next() {
                        Some(uri) => self.tracks_info(vec![uri]).await.ok().and_then(|t| t.into_iter().next()).and_then(|t| t.image_url),
                        None => None,
                    };
                    (i, cover)
                }
            })
            .buffer_unordered(4)
            .collect()
            .await;
        for (i, cover) in covers {
            if cover.is_some() {
                playlists[i].image_url = cover;
            }
        }
        playlists
    }

    /// The playlist service first (no Web API quota): its rows in one
    /// request, the songs from the track cache. The Web API is the fallback.
    /// Whether a playlist's page is kept on the phone, however old.
    pub fn playlist_saved(&self, id: String) -> bool {
        let key = format!("session:playlist5:{id}");
        self.inner.web.load_local::<PlaylistDetail>(&key, std::time::Duration::from_secs(365 * 86_400)).is_some()
    }

    /// Whether an album's page is kept on the phone, however old.
    pub fn album_saved(&self, id: String) -> bool {
        let key = format!("session:album:{id}");
        self.inner.web.load_local::<AlbumDetail>(&key, std::time::Duration::from_secs(365 * 86_400)).is_some()
    }

    pub async fn playlist(&self, id: String, refresh: bool) -> Result<PlaylistDetail, CoreError> {
        let web = &self.inner.web;
        let key = format!("session:playlist5:{id}");
        if !refresh {
            if let Some(fresh) = web.load_local::<PlaylistDetail>(&key, std::time::Duration::from_secs(20 * 60)) {
                return Ok(fresh);
            }
        }
        let since = web.changes();
        match self.session_playlist(&id).await {
            Ok(detail) => {
                web.save_local_since(&key, &detail, since);
                Ok(detail)
            }
            Err(error) => {
                log::info!("playlist {id} via Web API: {error}");
                if let Some(saved) = web.load_saved::<PlaylistDetail>(&key, std::time::Duration::from_secs(30 * 86_400)) {
                    return Ok(saved);
                }
                self.web_playlist(&id, refresh).await
            }
        }
    }

    async fn session_playlist(&self, id: &str) -> Result<PlaylistDetail, CoreError> {
        let session = self.inner.live_session().await?;
        let list = session_reads::playlist_entries(&session, id).await.map_err(web_error)?;
        let uris: Vec<String> = list
            .entries
            .iter()
            .map(|entry| entry.uri.clone())
            .filter(|uri| uri.starts_with("spotify:track:"))
            .collect();
        let known: HashMap<String, Track> =
            self.tracks_info(uris).await?.into_iter().map(|track| (track.uri.clone(), track)).collect();
        let tracks: Vec<Track> = list
            .entries
            .iter()
            .filter_map(|entry| {
                known.get(&entry.uri).map(|track| Track {
                    added_at_ms: entry.added_at_ms,
                    added_by: entry.added_by.clone(),
                    ..track.clone()
                })
            })
            .collect();
        if tracks.len() < list.entries.len() {
            let missing: Vec<&str> =
                list.entries.iter().map(|e| e.uri.as_str()).filter(|uri| !known.contains_key(*uri)).take(10).collect();
            log::warn!("playlist {id}: {} of {} rows resolved; missing {missing:?}", tracks.len(), list.entries.len());
        }
        let me = session.username();
        let owner = if list.owner_username.is_empty() {
            String::new()
        } else if list.owner_username == me {
            self.profile(false).await.map(|p| p.display_name).unwrap_or_else(|_| me.clone())
        } else {
            self.users(vec![list.owner_username.clone()])
                .await
                .into_iter()
                .next()
                .map(|face| face.name)
                .unwrap_or_else(|| list.owner_username.clone())
        };
        let followers = self.inner.web.cached_playlist_meta(id).map(|p| p.followers).unwrap_or_default();
        let image_url = list.image_url.or_else(|| tracks.first().and_then(|t| t.image_url.clone()));
        Ok(PlaylistDetail {
            playlist: Playlist {
                id: id.to_owned(),
                uri: format!("spotify:playlist:{id}"),
                name: list.name,
                description: list.description,
                owner,
                owner_id: list.owner_username,
                image_url,
                track_count: tracks.len() as u32,
                followers,
            },
            tracks,
        })
    }

    /// The Web API read of a playlist, for when the session cannot answer.
    async fn web_playlist(&self, id: &str, refresh: bool) -> Result<PlaylistDetail, CoreError> {
        let web = &self.inner.web;
        let meta = web.playlist_meta(id, refresh).await;
        let tracks = match web.playlist_items(id, refresh).await {
            Ok(tracks) => tracks,
            Err(error) => match error.downcast::<webapi::Cut<Track>>() {
                Ok(cut) => cut.0,
                Err(error) => return Err(web_error(error)),
            },
        };
        let mut playlist = match meta {
            Ok(playlist) => playlist,
            Err(error) => match self.known_playlist(id).await {
                Some(known) => known,
                None => return Err(web_error(error)),
            },
        };
        if playlist.image_url.is_none() {
            playlist.image_url = tracks.first().and_then(|t| t.image_url.clone());
        }
        if playlist.track_count == 0 {
            playlist.track_count = tracks.len() as u32;
        }
        Ok(PlaylistDetail { playlist, tracks })
    }

    /// A playlist's details without the Web API: the library's rootlist
    /// copy, else its attributes over the session.
    async fn known_playlist(&self, id: &str) -> Option<Playlist> {
        let saved = self
            .inner
            .web
            .load_saved::<Vec<Playlist>>("session:rootlist", std::time::Duration::from_secs(30 * 86_400))
            .and_then(|all| all.into_iter().find(|p| p.id == id));
        if saved.is_some() {
            return saved;
        }
        let session = self.inner.live_session().await.ok()?;
        session_reads::playlist_info(&session, id).await.ok()
    }

    /// The session's collection first (no Web API quota); the Web API when
    /// the session cannot read it. An empty collection asks the Web API
    /// too, in case Spotify moved the songs to another set.
    pub async fn liked_tracks(&self, offset: u32, limit: u32, refresh: bool) -> Result<TrackPage, CoreError> {
        let web = &self.inner.web;
        let read = async {
            let session = self.inner.live_session().await?;
            collection::liked_tracks(web, &session, offset, limit, refresh).await.map_err(web_error)
        };
        match read.await {
            Ok(page) if page.total > 0 => Ok(page),
            Ok(page) => Ok(web.liked_tracks(offset, limit, refresh).await.unwrap_or(page)),
            Err(error) => {
                log::info!("liked songs via the Web API: {error}");
                web.liked_tracks(offset, limit, refresh).await.map_err(web_error)
            }
        }
    }

    /// Session first, like [Self::liked_tracks].
    pub async fn saved_albums(&self, refresh: bool) -> Result<Vec<Album>, CoreError> {
        let web = &self.inner.web;
        let read = async {
            let session = self.inner.live_session().await?;
            collection::saved_albums(web, &session, refresh).await.map_err(web_error)
        };
        match read.await {
            Ok(albums) if !albums.is_empty() => Ok(albums),
            Ok(albums) => Ok(web.saved_albums(refresh).await.unwrap_or(albums)),
            Err(error) => {
                log::info!("saved albums via the Web API: {error}");
                web.saved_albums(refresh).await.map_err(web_error)
            }
        }
    }

    /// Over the session first (no Web API quota; kept a week, an album does
    /// not change); the Web API as the fallback.
    pub async fn album(&self, id: String, refresh: bool) -> Result<AlbumDetail, CoreError> {
        let web = &self.inner.web;
        let key = format!("session:album:{id}");
        if !refresh {
            if let Some(detail) = web.load_local::<AlbumDetail>(&key, std::time::Duration::from_secs(7 * 86_400)) {
                return Ok(detail);
            }
        }
        let read = async {
            let session = self.inner.live_session().await?;
            session_reads::album(&session, &id).await.map_err(web_error)
        };
        match read.await {
            Ok(detail) => {
                web.save_local(&key, &detail);
                Ok(detail)
            }
            Err(error) => {
                log::info!("album {id} via Web API: {error}");
                web.album(&id, refresh).await.map_err(web_error)
            }
        }
    }

    /// Session first, like [Self::liked_tracks].
    pub async fn saved_shows(&self, refresh: bool) -> Result<Vec<Show>, CoreError> {
        let web = &self.inner.web;
        let read = async {
            let session = self.inner.live_session().await?;
            collection::saved_shows(web, &session, refresh).await.map_err(web_error)
        };
        match read.await {
            Ok(shows) if !shows.is_empty() => Ok(shows),
            Ok(shows) => Ok(web.saved_shows(refresh).await.unwrap_or(shows)),
            Err(error) => {
                log::info!("saved shows via the Web API: {error}");
                web.saved_shows(refresh).await.map_err(web_error)
            }
        }
    }

    /// A podcast and its latest 50 episodes, newest first.
    /// Over the session first (no Web API quota; kept an hour), with the
    /// resume points the Web API last gave; the Web API as the fallback.
    pub async fn show(&self, id: String, refresh: bool) -> Result<ShowDetail, CoreError> {
        let web = &self.inner.web;
        let key = format!("session:show:{id}");
        let fresh = if refresh {
            None
        } else {
            web.load_local::<ShowDetail>(&key, std::time::Duration::from_secs(3600))
        };
        let read = async {
            if let Some(detail) = fresh {
                return Ok(detail);
            }
            let session = self.inner.live_session().await?;
            let detail = session_reads::show(&session, &id).await.map_err(web_error)?;
            web.save_local(&key, &detail);
            Ok::<_, CoreError>(detail)
        };
        match read.await {
            Ok(mut detail) => {
                let progress = web.cached_show_progress(&id);
                for episode in &mut detail.episodes {
                    if let Some((at, done)) = progress.get(&episode.uri) {
                        episode.resume_position_ms = *at;
                        episode.fully_played = *done;
                    }
                }
                Ok(detail)
            }
            Err(error) => {
                log::info!("show {id} via Web API: {error}");
                web.show(&id, refresh).await.map_err(web_error)
            }
        }
    }

    /// Over the session first (no Web API quota, and Spotify refuses
    /// development-mode apps an artist's top tracks; cached a day); the
    /// Web API as the fallback.
    pub async fn artist(&self, id: String, refresh: bool) -> Result<ArtistDetail, CoreError> {
        let web = &self.inner.web;
        let key = format!("session:artist:{id}");
        if !refresh {
            if let Some(detail) = web.load_local::<ArtistDetail>(&key, std::time::Duration::from_secs(86_400)) {
                return Ok(detail);
            }
        }
        let read = async {
            let session = self.inner.live_session().await?;
            session_reads::artist(&session, &id).await.map_err(web_error)
        };
        match read.await {
            Ok(detail) => {
                web.save_local(&key, &detail);
                Ok(detail)
            }
            Err(error) => {
                log::info!("artist {id} via Web API: {error}");
                web.artist(&id, refresh).await.map_err(web_error)
            }
        }
    }

    // ------------------------------------------------ library writes --

    /// Save (or with `on` false, remove) songs, albums, podcasts or playlists,
    /// over the session (the collection and the rootlist); what it refuses
    /// goes through the Web API.
    pub async fn set_saved(&self, uris: Vec<String>, on: bool) -> Result<(), CoreError> {
        // Playlists: the session's rootlist first, the Web API if that fails.
        let (playlists, mut uris): (Vec<String>, Vec<String>) =
            uris.into_iter().partition(|uri| uri.starts_with("spotify:playlist:"));
        if !playlists.is_empty() {
            let edit = async {
                let session = self.inner.live_session().await?;
                playlist_edit::set_followed(&session, &playlists, on).await.map_err(web_error)
            };
            match edit.await {
                Ok(()) => playlist_edit::forget_rootlist(&self.inner.web),
                Err(error) => {
                    log::info!("follow playlists via Web API: {error}");
                    uris.extend(playlists);
                }
            }
        }
        if uris.is_empty() {
            return Ok(());
        }
        // Songs, albums and shows: the session's collection; the Web API
        // takes what it could not write.
        let web = &self.inner.web;
        let rest = match self.inner.live_session().await {
            Ok(session) => {
                let rest = collection::set_saved(web, &session, &uris, on).await;
                if rest.len() < uris.len() {
                    // Its saved reads are behind now.
                    web.forget_library();
                }
                rest
            }
            Err(error) => {
                log::info!("library write via the Web API: {error}");
                uris
            }
        };
        if rest.is_empty() {
            return Ok(());
        }
        web.set_saved(&rest, on).await.map_err(web_error)?;
        // The Web API's own copies are marked; the session's are behind too.
        if rest.iter().any(|uri| uri.starts_with("spotify:playlist:")) {
            playlist_edit::forget_rootlist(web);
        }
        collection::forget_sets();
        Ok(())
    }

    /// Whether each URI is in the library, in order: songs, albums and
    /// podcasts from the session's collection, the rest from the Web API.
    pub async fn saved(&self, uris: Vec<String>) -> Result<Vec<bool>, CoreError> {
        let web = &self.inner.web;
        let known = match self.inner.live_session().await {
            Ok(session) => collection::contains(web, &session, &uris).await.unwrap_or_else(|error| {
                log::info!("saved via the Web API: {error:#}");
                vec![None; uris.len()]
            }),
            Err(_) => vec![None; uris.len()],
        };
        let rest: Vec<String> = uris.iter().zip(&known).filter(|(_, k)| k.is_none()).map(|(uri, _)| uri.clone()).collect();
        let mut answers = if rest.is_empty() {
            Vec::new()
        } else {
            web.saved(&rest).await.map_err(web_error)?
        }
        .into_iter();
        Ok(known.into_iter().map(|k| k.unwrap_or_else(|| answers.next().unwrap_or(false))).collect())
    }

    // Playlist writes go over the session first, which has no Web API quota
    // to run out; the Web API is the fallback.

    pub async fn create_playlist(&self, name: String, description: String) -> Result<Playlist, CoreError> {
        let edit = async {
            let session = self.inner.live_session().await?;
            playlist_edit::create(&session, &name, &description).await.map_err(web_error)
        };
        match edit.await {
            Ok(playlist) => {
                playlist_edit::forget_rootlist(&self.inner.web);
                Ok(playlist)
            }
            Err(error) => {
                log::info!("create playlist via Web API: {error}");
                let playlist = self.inner.web.create_playlist(&name, &description).await.map_err(web_error)?;
                playlist_edit::forget_rootlist(&self.inner.web);
                Ok(playlist)
            }
        }
    }

    pub async fn add_to_playlist(&self, id: String, uris: Vec<String>, position: Option<u32>) -> Result<(), CoreError> {
        let edit = async {
            let session = self.inner.live_session().await?;
            playlist_edit::add(&session, &id, &uris, position).await.map_err(web_error)
        };
        match edit.await {
            Ok(()) => {
                playlist_edit::forget_playlist(&self.inner.web, &id);
                Ok(())
            }
            Err(error) => {
                log::info!("add to playlist {id} via Web API: {error}");
                self.inner.web.add_to_playlist(&id, &uris, position).await.map_err(web_error)?;
                playlist_edit::forget_playlist(&self.inner.web, &id);
                Ok(())
            }
        }
    }

    pub async fn remove_from_playlist(&self, id: String, uris: Vec<String>) -> Result<(), CoreError> {
        let edit = async {
            let session = self.inner.live_session().await?;
            playlist_edit::remove(&session, &id, &uris).await.map_err(web_error)
        };
        match edit.await {
            Ok(()) => {
                playlist_edit::forget_playlist(&self.inner.web, &id);
                Ok(())
            }
            Err(error) => {
                log::info!("remove from playlist {id} via Web API: {error}");
                self.inner.web.remove_from_playlist(&id, &uris).await.map_err(web_error)?;
                playlist_edit::forget_playlist(&self.inner.web, &id);
                Ok(())
            }
        }
    }

    pub async fn edit_playlist(&self, id: String, name: String, description: String) -> Result<(), CoreError> {
        let edit = async {
            let session = self.inner.live_session().await?;
            playlist_edit::edit(&session, &id, &name, &description).await.map_err(web_error)
        };
        match edit.await {
            Ok(()) => {
                playlist_edit::forget_playlist(&self.inner.web, &id);
                Ok(())
            }
            Err(error) => {
                log::info!("edit playlist {id} via Web API: {error}");
                self.inner.web.edit_playlist(&id, &name, &description).await.map_err(web_error)?;
                playlist_edit::forget_playlist(&self.inner.web, &id);
                Ok(())
            }
        }
    }

    /// New albums and singles (last 90 days) from the artists the user
    /// listens to most and lately. Cached 12 h; an older copy answers at
    /// once while a fresh one is read in the background.
    pub async fn new_releases(&self, refresh: bool) -> Result<Vec<Album>, CoreError> {
        const KEY: &str = "session:releases";
        let web = &self.inner.web;
        if !refresh {
            if let Some(fresh) = web.load_local::<Vec<Album>>(KEY, std::time::Duration::from_secs(12 * 3600)) {
                return Ok(fresh);
            }
            if let Some(stale) = web.load_local::<Vec<Album>>(KEY, std::time::Duration::from_secs(30 * 86_400)) {
                let inner = self.inner.clone();
                tokio::spawn(async move {
                    if let Err(error) = read_releases(&inner).await {
                        log::info!("new releases: {error:#}");
                    }
                });
                return Ok(stale);
            }
        }
        read_releases(&self.inner).await
    }

    /// Names and photos of playlist contributors, cached a week; users
    /// that fail to load are left out.
    pub async fn users(&self, ids: Vec<String>) -> Vec<session_reads::UserFace> {
        use futures_util::{StreamExt, stream};
        let web = &self.inner.web;
        let ttl = std::time::Duration::from_secs(7 * 86_400);
        let mut faces = Vec::new();
        let mut missing = Vec::new();
        for id in ids {
            match web.load_local::<session_reads::UserFace>(&format!("user:{id}"), ttl) {
                Some(face) => faces.push(face),
                None => missing.push(id),
            }
        }
        if missing.is_empty() {
            return faces;
        }
        let Ok(session) = self.inner.live_session().await else {
            return faces;
        };
        let fetched: Vec<_> = stream::iter(missing)
            .map(|id| {
                let session = session.clone();
                async move { session_reads::user(&session, &id).await }
            })
            .buffer_unordered(4)
            .collect()
            .await;
        for result in fetched {
            match result {
                Ok(face) => {
                    web.save_local(&format!("user:{}", face.id), &face);
                    faces.push(face);
                }
                Err(error) => log::info!("user profile: {error:#}"),
            }
        }
        faces
    }

    /// Songs played on any device of the account (a PC, a speaker) after
    /// `after_ms` (Unix ms), newest first, at most 50: what the listening
    /// stats add to the phone's own log.
    pub async fn plays_since(&self, after_ms: u64) -> Result<Vec<RecentPlay>, CoreError> {
        self.inner.web.plays_after(after_ms).await.map_err(web_error)
    }

    /// What was played lately, from the session (one row per playlist,
    /// album or artist, cached 5 min); the Web API when the session cannot
    /// answer, and a saved copy when neither does.
    pub async fn recently_played(&self, refresh: bool) -> Result<Vec<RecentPlay>, CoreError> {
        const KEY: &str = "session:recent";
        let web = &self.inner.web;
        if !refresh {
            if let Some(plays) = web.load_local::<Vec<RecentPlay>>(KEY, std::time::Duration::from_secs(300)) {
                return Ok(plays);
            }
        }
        let read = async {
            let session = self.inner.live_session().await?;
            collection::recently_played(&session).await.map_err(web_error)
        };
        match read.await {
            Ok(plays) if !plays.is_empty() => {
                web.save_local(KEY, &plays);
                return Ok(plays);
            }
            Ok(_) => {}
            Err(error) => log::info!("recently played via the Web API: {error}"),
        }
        match web.recently_played(refresh).await {
            Ok(plays) => Ok(plays),
            Err(error) => web
                .load_local::<Vec<RecentPlay>>(KEY, std::time::Duration::from_secs(30 * 86_400))
                .ok_or_else(|| web_error(error)),
        }
    }

    pub async fn top_tracks(&self, refresh: bool) -> Result<Vec<Track>, CoreError> {
        self.inner.web.top_tracks(refresh).await.map_err(web_error)
    }

    pub async fn top_artists(&self, refresh: bool) -> Result<Vec<Artist>, CoreError> {
        self.inner.web.top_artists(refresh).await.map_err(web_error)
    }

    /// Lyrics for a track: Spotify's, else LRCLIB's; None when nobody has them.
    pub async fn lyrics(
        &self,
        track_uri: String,
        title: String,
        artists: String,
        album: String,
        duration_ms: u32,
    ) -> Result<Option<Lyrics>, CoreError> {
        // A dead session only costs the Spotify source; LRCLIB still answers.
        let _ = self.inner.ensure_session().await;
        let session = self.inner.with_session(Session::clone);
        let query = lyrics::Query {
            track_uri: &track_uri,
            title: &title,
            artist: &artists,
            album: &album,
            duration_ms,
        };
        lyrics::fetch(session.as_ref(), &self.inner.cache_dir, &query)
            .await
            .map_err(web_error)
    }

    /// The same lines in `target` ("pt-BR"), kept on disk for a year. None
    /// when the song is already in that language. `email`, when given,
    /// raises the free service's daily allowance for whoever set it.
    pub async fn lyrics_translation(
        &self,
        track_uri: String,
        lines: Vec<String>,
        target: String,
        email: Option<String>,
    ) -> Result<Option<LyricsTranslation>, CoreError> {
        let id = track_uri.rsplit(':').next().unwrap_or(&track_uri);
        translate::translate(&self.inner.cache_dir, id, &lines, &target, email.as_deref())
            .await
            .map_err(web_error)
    }

    pub async fn search(&self, query: String) -> Result<SearchResults, CoreError> {
        self.inner.web.search(&query).await.map_err(web_error)
    }

    // ------------------------------------------------- playback --

    /// Reconnect with the credential saved by an earlier sign-in.
    /// Returns the username, or None when no credential is stored.
    pub async fn restore_session(&self) -> Result<Option<String>, CoreError> {
        if self.is_connected() {
            return Ok(self.inner.with_session(|s| s.username()));
        }
        let Some(credentials) = self.inner.cache()?.credentials() else {
            return Ok(None);
        };
        self.inner.connect(credentials, false).await.map(Some)
    }

    pub fn is_connected(&self) -> bool {
        self.inner.connected.lock().unwrap().is_some()
    }

    /// The app is back on screen. After a long pause it was likely frozen
    /// and its session dead without knowing: replace it now, the paused
    /// song carried over, before the first tap needs it.
    pub async fn wake(&self) {
        if self.inner.offline_play().is_some() || self.inner.web.is_offline() || !self.inner.paused_long() {
            return;
        }
        if let Err(error) = self.inner.renew_session().await {
            log::info!("session not renewed: {error}");
        }
    }

    /// Whether the phone reaches the internet; offline, requests fail at once
    /// and what was kept answers.
    pub fn set_online(&self, online: bool) {
        self.inner.web.set_offline(!online);
    }

    /// The phone has a network again, or a different one: bring the session
    /// back now rather than at the next tap, so what was playing goes on and
    /// the screens load. Started without a network, this is the sign-in.
    pub async fn network_back(&self) {
        let result = if self.is_connected() {
            self.inner.ensure_session().await
        } else {
            self.restore_session().await.map(|_| ())
        };
        if let Err(error) = result {
            log::info!("network back, session not yet: {error}");
        }
    }

    /// The signed-in account's username (for its liked-songs context URI).
    pub fn username(&self) -> Option<String> {
        self.inner.with_session(|s| s.username())
    }

    /// Play a playlist, album, artist or liked-songs context. Spotify
    /// resolves its tracks, keeps the queue and continues with similar
    /// songs (autoplay) after the end. Starts at `track_uri` if given.
    pub async fn play_context(
        &self,
        context_uri: String,
        track_uri: Option<String>,
        shuffle: bool,
    ) -> Result<(), CoreError> {
        let options = self.inner.load_options(track_uri.map(PlayingTrack::Uri), shuffle);
        self.inner
            .load(LoadRequest::from_context_uri(context_uri, options))
            .await
    }

    /// Play an explicit list (a filtered or sorted view, search results),
    /// starting at `start_index`. Links and URIs are both accepted.
    pub async fn play_tracks(&self, uris: Vec<String>, start_index: u32, shuffle: bool) -> Result<(), CoreError> {
        let uris = uris
            .iter()
            .map(|uri| parse_track(uri).map(|t| t.to_uri()))
            .collect::<Result<Vec<_>, _>>()?;
        if uris.is_empty() {
            return Err(CoreError::Playback("fila vazia".into()));
        }
        let options = self.inner.load_options(Some(PlayingTrack::Index(start_index)), shuffle);
        self.inner.load(LoadRequest::from_tracks(uris, options)).await
    }

    /// Play an episode with its show as the context (the next episode
    /// follows), from `position_ms`. librespot streams only audio Spotify
    /// hosts itself, so an episode served from the publisher's own feed is
    /// refused here with a clear reason instead of failing in the player.
    pub async fn play_episode(&self, show_id: String, episode_uri: String, position_ms: u32) -> Result<(), CoreError> {
        let uri = SpotifyUri::from_uri(&episode_uri)
            .ok()
            .filter(|uri| matches!(uri, SpotifyUri::Episode { .. }))
            .ok_or_else(|| CoreError::Playback(format!("episódio inválido: {episode_uri}")))?;
        let session = self.inner.live_session().await?;
        match librespot_metadata::Episode::get(&session, &uri).await {
            Ok(episode) if episode.audio.is_empty() => {
                return Err(CoreError::Playback(
                    if episode.external_url.is_empty() {
                        "este episódio não tem áudio que o Nexfy consiga tocar"
                    } else {
                        "este episódio fica hospedado fora do Spotify e o Nexfy não consegue tocá-lo"
                    }
                    .into(),
                ));
            }
            Ok(_) => {}
            // The player reports it if it really cannot load.
            Err(error) => log::info!("episode {episode_uri} metadata: {error}"),
        }
        let mut options = self.inner.load_options(Some(PlayingTrack::Uri(episode_uri)), false);
        options.seek_to = position_ms;
        self.inner
            .load(LoadRequest::from_context_uri(format!("spotify:show:{show_id}"), options))
            .await
    }

    /// The radio of a song or artist (`spotify:track:` / `spotify:artist:`),
    /// for playing it on whichever device plays. The Web API refuses
    /// recommendations to development-mode apps; the session reads the
    /// radio Spotify's own clients use. Cached a day.
    pub async fn radio(&self, seed_uri: String) -> Result<session_reads::Radio, CoreError> {
        let web = &self.inner.web;
        let key = format!("session:radio:{seed_uri}");
        if let Some(radio) = web.load_local::<session_reads::Radio>(&key, std::time::Duration::from_secs(86_400)) {
            return Ok(radio);
        }
        let session = self.inner.live_session().await?;
        let radio = session_reads::radio(&session, &seed_uri).await.map_err(web_error)?;
        web.save_local(&key, &radio);
        Ok(radio)
    }

    /// Play the radio of a song or artist on this phone.
    pub async fn start_radio(&self, seed_uri: String) -> Result<(), CoreError> {
        let radio = self.radio(seed_uri).await?;
        match radio.context_uri {
            Some(context) => self.play_context(context, None, false).await,
            None => self.play_tracks(radio.track_uris, 0, false).await,
        }
    }

    /// Jump to a song of the current context (from the queue view).
    pub async fn skip_to(&self, track_uri: String) -> Result<(), CoreError> {
        let context = self.inner.queue.lock().unwrap().context_uri.clone();
        let context = context.ok_or_else(|| CoreError::Playback("nada tocando".into()))?;
        let shuffle = self.inner.queue.lock().unwrap().shuffle;
        self.play_context(context, Some(track_uri), shuffle).await
    }

    /// Add a song to Spotify's queue ("Na fila"): it plays before the rest
    /// of the context, on whichever device is playing this session.
    pub async fn add_to_queue(&self, track_uri: String) -> Result<(), CoreError> {
        let uri = parse_track(&track_uri)?;
        self.inner.ensure_session().await?;
        self.inner.with_spirc(|spirc| spirc.add_to_queue(uri))
    }

    /// Pause, resume and seek go straight to this phone's player when a song
    /// is loaded here: instant, and offline too. Spirc follows the player's
    /// events and tells the other devices once the network allows.
    pub fn seek(&self, position_ms: u32) -> Result<(), CoreError> {
        if self.inner.loaded.load(Ordering::Relaxed) {
            return self.inner.with_player(|player| player.seek(position_ms));
        }
        self.inner.with_spirc(|spirc| spirc.set_position_ms(position_ms))
    }

    pub fn pause(&self) -> Result<(), CoreError> {
        log::info!("pause");
        self.inner.with_player(|player| player.pause())
    }

    /// With nothing loaded here, activates this device first: Spirc drops
    /// commands while another device holds the session.
    pub async fn resume(&self) -> Result<(), CoreError> {
        log::info!("resume");
        if self.inner.loaded.load(Ordering::Relaxed) {
            // Paused long, the session may have died unnoticed and the rest of
            // the song could not stream: a new one first, the song carried
            // over, and played through it.
            if self.inner.offline_play().is_none() && !self.inner.web.is_offline() && self.inner.paused_long() {
                if let Ok(true) = self.inner.renew_session().await {
                    return self.inner.with_spirc(|spirc| spirc.play());
                }
            }
            if self.inner.orphaned.load(Ordering::Relaxed) {
                // The song is left over from a session that is gone: playing
                // it there is silence. Only loading it again sounds.
                return Err(CoreError::Playback("Toque a música de novo".into()));
            }
            return self.inner.with_player(|player| player.play());
        }
        self.inner.ensure_session().await?;
        self.inner.with_spirc(|spirc| spirc.activate().and_then(|_| spirc.play()))
    }

    /// Play again what the screen shows, with nothing in the player behind it
    /// or nothing behind the song still in it. Resuming then went nowhere:
    /// the counter ran with no sound, or the song loaded for ever, until
    /// another song was tapped. The player is emptied when the connection
    /// comes back and the server's copy of the playback lacks the current
    /// song; and a song paused for long keeps its place in the player while
    /// the stream feeding it dies with the session, so playing it again from
    /// there is silence. Loading it anew is what sounds in both cases.
    pub async fn resume_from(
        &self,
        track_uri: String,
        context_uri: Option<String>,
        next_uris: Vec<String>,
        position_ms: u32,
        shuffle: bool,
    ) -> Result<(), CoreError> {
        if self.inner.offline_play().is_some() {
            return self.resume().await;
        }
        // A song left over from a session renewed without it: its stream died
        // with that session, so it loads again below.
        let orphaned = self.inner.orphaned.load(Ordering::Relaxed);
        if self.inner.loaded.load(Ordering::Relaxed) && !orphaned {
            // Songs on the phone play with no session, and a short pause
            // outlives none: the player goes on where it stopped.
            if self.inner.web.is_offline() || !self.inner.paused_long() {
                return self.inner.with_player(|player| player.play());
            }
            match self.inner.renew_session().await {
                // The song came over to the new session, which loaded it
                // again where it was: play it there.
                Ok(true) => return self.inner.with_spirc(|spirc| spirc.play()),
                // Nothing came over (the Connect device had already lost the
                // song with its session): load it again below.
                Ok(false) => log::info!("long pause, nothing carried over"),
                // No new session, so none to load over: the song may be on
                // the phone, and then it plays from where it stopped.
                Err(error) => {
                    log::warn!("session not renewed ({error}): playing what is loaded");
                    return self.inner.with_player(|player| player.play());
                }
            }
        }
        self.load_again(track_uri, context_uri, next_uris, position_ms, shuffle).await
    }

    /// Load the song shown again where it is, whatever the player holds: it
    /// says it plays but no sound comes out (a stream that died under it).
    pub async fn reload_from(
        &self,
        track_uri: String,
        context_uri: Option<String>,
        next_uris: Vec<String>,
        position_ms: u32,
        shuffle: bool,
    ) -> Result<(), CoreError> {
        if self.inner.offline_play().is_some() {
            return self.resume().await;
        }
        self.load_again(track_uri, context_uri, next_uris, position_ms, shuffle).await
    }
}

impl NexfyCore {
    async fn load_again(
        &self,
        track_uri: String,
        context_uri: Option<String>,
        next_uris: Vec<String>,
        position_ms: u32,
        shuffle: bool,
    ) -> Result<(), CoreError> {
        log::info!("resume: loading {track_uri} again at {position_ms} ms");
        let request = match context_uri.filter(|uri| !uri.is_empty()) {
            Some(context) => {
                let mut options = self.inner.load_options(Some(PlayingTrack::Uri(track_uri)), shuffle);
                options.seek_to = position_ms;
                LoadRequest::from_context_uri(context, options)
            }
            None => {
                let uris = std::iter::once(&track_uri)
                    .chain(next_uris.iter())
                    .map(|uri| parse_track(uri).map(|t| t.to_uri()))
                    .collect::<Result<Vec<_>, _>>()?;
                let mut options = self.inner.load_options(Some(PlayingTrack::Index(0)), false);
                options.seek_to = position_ms;
                LoadRequest::from_tracks(uris, options)
            }
        };
        self.inner.load(request).await
    }
}

#[uniffi::export(async_runtime = "tokio")]
impl NexfyCore {
    /// Toggles from what the player is doing, not what the screen last showed.
    pub async fn play_pause(&self) -> Result<(), CoreError> {
        if self.inner.playing.load(Ordering::Relaxed) {
            self.pause()
        } else {
            self.resume().await
        }
    }

    pub async fn next(&self) -> Result<(), CoreError> {
        if let Some(play) = self.inner.offline_play() {
            // Said as online is: a skip past the end went quietly nowhere.
            if !play.skip(true, true) {
                return Err(CoreError::Playback("Nada a seguir na fila".into()));
            }
            return Ok(());
        }
        // Nothing after this song: Spirc would stop and go back to the
        // context's first song, which looked like a skip undone.
        {
            let queue = self.inner.queue.lock().unwrap();
            if queue.current.is_some() && queue.next.is_empty() && queue.repeat == RepeatMode::Off {
                return Err(CoreError::Playback("Nada a seguir na fila".into()));
            }
        }
        self.inner.ensure_session().await?;
        self.inner.with_spirc(|spirc| spirc.next())
    }

    pub async fn previous(&self) -> Result<(), CoreError> {
        if let Some(play) = self.inner.offline_play() {
            play.skip(false, true);
            return Ok(());
        }
        self.inner.ensure_session().await?;
        self.inner.with_spirc(|spirc| spirc.prev())
    }

    pub fn set_shuffle(&self, shuffle: bool) -> Result<(), CoreError> {
        if let Some(play) = self.inner.offline_play() {
            play.set_shuffle(shuffle);
            self.inner.update_queue(|queue| play.show(queue));
            return Ok(());
        }
        self.inner.with_spirc(|spirc| spirc.shuffle(shuffle))
    }

    pub fn set_repeat(&self, repeat: RepeatMode) -> Result<(), CoreError> {
        if let Some(play) = self.inner.offline_play() {
            play.set_repeat(repeat);
            self.inner.update_queue(|queue| play.show(queue));
            return Ok(());
        }
        self.inner.with_spirc(|spirc| match repeat {
            RepeatMode::Off => spirc.repeat_track(false).and_then(|_| spirc.repeat(false)),
            RepeatMode::All => spirc.repeat_track(false).and_then(|_| spirc.repeat(true)),
            RepeatMode::One => spirc.repeat(false).and_then(|_| spirc.repeat_track(true)),
        })
    }

    /// Lower the volume while another app speaks (audio focus "can duck").
    pub fn set_ducked(&self, ducked: bool) {
        self.inner.levels.set_ducked(ducked)
    }

    // ---------------------------------------------------------- sound --

    pub fn sound_settings(&self) -> SoundSettings {
        // Read on its own: a lock taken inside the struct literal would last
        // to its end, and stream_quality takes the same one.
        let quality = *self.inner.quality.lock().unwrap();
        SoundSettings {
            quality,
            active_quality: self.inner.stream_quality(),
            normalize: self.inner.levels.normalize(),
        }
    }

    /// From the next song on; downloads pick the new quality's files.
    pub fn set_audio_quality(&self, quality: AudioQuality) {
        quality.save(&self.inner.cache_dir);
        *self.inner.quality.lock().unwrap() = quality;
        self.inner.offline.set_quality(quality);
        self.inner.apply_quality();
    }

    /// Whether the phone is on mobile data, for the Auto quality.
    pub fn set_metered(&self, metered: bool) {
        if self.inner.metered.swap(metered, Ordering::Relaxed) != metered {
            self.inner.apply_quality();
        }
    }

    /// Heard at once, even mid-song.
    pub fn set_normalize(&self, on: bool) {
        self.inner.levels.set_normalize(on);
        sound::save_normalize(&self.inner.cache_dir, on);
    }

    pub fn equalizer(&self) -> EqualizerState {
        self.inner.equalizer.state()
    }

    /// Heard within a few ms and kept for the next start. Only this phone's
    /// output: other Connect devices play their own sound.
    pub fn set_equalizer(&self, enabled: bool, preamp_db: f32, gains_db: Vec<f32>) {
        self.inner.equalizer.set(enabled, preamp_db, &gains_db)
    }

    /// Built-in presets first, then the user's.
    pub fn equalizer_presets(&self) -> Vec<EqualizerPreset> {
        self.inner.equalizer.presets()
    }

    pub fn save_equalizer_preset(&self, name: String, gains_db: Vec<f32>) -> Result<(), CoreError> {
        self.inner.equalizer.save_preset(&name, &gains_db).map_err(CoreError::Web)
    }

    pub fn delete_equalizer_preset(&self, name: String) {
        self.inner.equalizer.delete_preset(&name)
    }

    /// Extra gain from 0 to 1 over everything else, for the sleep timer's
    /// fade out; the caller sets it back to 1.
    pub fn set_fade(&self, gain: f64) {
        self.inner.levels.set_fade(gain)
    }

    pub fn audio_pulse(&self) -> AudioPulse {
        self.inner.pulse.at(std::time::Instant::now())
    }

    pub fn queue_state(&self) -> QueueState {
        self.inner.queue.lock().unwrap().clone()
    }

    /// Metadata for queue entries (cached per track), in the given order.
    pub async fn tracks_info(&self, uris: Vec<String>) -> Result<Vec<Track>, CoreError> {
        let missing: Vec<String> = {
            let cache = self.inner.track_cache.lock().unwrap();
            uris.iter().filter(|uri| !cache.contains_key(*uri)).cloned().collect()
        };
        if !missing.is_empty() {
            self.inner.ensure_session().await?;
            let session = self
                .inner
                .with_session(Session::clone)
                .ok_or_else(|| CoreError::Session("não conectado".into()))?;
            let fetched = session_reads::tracks(&session, &missing).await;
            let mut cache = self.inner.track_cache.lock().unwrap();
            if cache.len() > TRACK_CACHE_MAX {
                cache.clear();
            }
            for track in fetched {
                cache.insert(track.uri.clone(), track);
            }
            save_track_cache(&self.inner.cache_dir, &cache);
        }
        let cache = self.inner.track_cache.lock().unwrap();
        Ok(uris.iter().filter_map(|uri| cache.get(uri).cloned()).collect())
    }


    // ---------------------------------------------- songs on the phone --

    /// How much the audio cache holds and may hold.
    pub fn cache_info(&self) -> CacheInfo {
        self.inner.offline.info(self.inner.cache.get())
    }

    /// Audio cache size, at once: past it, the songs heard longest ago go
    /// first, and the kept ones never.
    pub fn set_cache_limit(&self, bytes: u64) {
        self.inner.offline.set_limit(bytes);
        if let Some(cache) = self.inner.cache.get() {
            if let Err(e) = cache.set_size_limit(bytes) {
                log::warn!("audio cache not pruned: {e}");
            }
        }
    }

    pub fn clear_audio_cache(&self) {
        self.inner.offline.clear(self.inner.cache.get())
    }

    /// The songs of the kept playlists and albums: the audio cache keeps
    /// them whatever its limit.
    pub fn set_kept_songs(&self, uris: Vec<String>) {
        self.inner.offline.set_kept(uris);
        self.inner.pin_kept();
    }

    /// Forget the pages' data kept for showing them at once; they load again.
    pub fn clear_data_cache(&self) {
        self.inner.web.clear_cache()
    }

    /// How many of these songs are on the phone already. Read from the
    /// cache alone: with no session (no network, or not yet signed in) a
    /// kept list showed none of its songs on the phone.
    pub fn cached_count(&self, uris: Vec<String>) -> u32 {
        self.inner.cache().map(|cache| self.inner.offline.cached_count(&cache, &uris)).unwrap_or(0)
    }

    /// How many of these songs no file plays for this account (removed, or
    /// not in its country): a kept list is complete without them.
    pub fn unavailable_count(&self, uris: Vec<String>) -> u32 {
        self.inner.offline.unavailable_count(&uris)
    }

    /// Download songs into the audio cache, one at a time with a pause
    /// between downloads, like a listener would fetch them. Returns how
    /// many were downloaded now.
    pub async fn cache_tracks(&self, uris: Vec<String>) -> Result<u32, CoreError> {
        let session = self.inner.live_session().await?;
        let mut downloaded = 0;
        for uri in uris {
            match self.inner.offline.download(&session, &uri).await {
                Ok(true) => {
                    downloaded += 1;
                    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                }
                Ok(false) => {}
                Err(error) => log::info!("could not cache {uri}: {error:#}"),
            }
        }
        // The songs just downloaded have files now: kept ones get pinned.
        self.inner.pin_kept();
        Ok(downloaded)
    }

    /// Play songs on the phone with no connection: those of `uris` here
    /// (audio, key and metadata), from `start_index` when that one is, else
    /// from the first. Returns how many of them can play.
    pub async fn play_offline(&self, uris: Vec<String>, start_index: u32, shuffle: bool) -> Result<u32, CoreError> {
        let inner = &self.inner;
        let session = inner.offline_session()?;
        let uris: Vec<String> = uris.iter().filter_map(|uri| parse_track(uri).ok()).map(|t| t.to_uri()).collect();
        let wanted = uris.get(start_index as usize).cloned();
        let mut here = Vec::new();
        for uri in uris {
            if offline::playable_offline(&session, &uri).await {
                here.push(uri);
            }
        }
        if here.is_empty() {
            return Err(CoreError::Playback("Sem conexão: nenhuma dessas músicas está no aparelho".into()));
        }
        let start = wanted.and_then(|uri| here.iter().position(|u| *u == uri)).unwrap_or(0);
        let player = inner.build_player(&session)?;
        // One player at a time.
        let _ = inner.with_online_player(|player| player.stop());
        let repeat = inner.queue.lock().unwrap().repeat;
        let count = here.len() as u32;
        let play = offline_play::OfflinePlay::start(inner, player, here, start, shuffle, repeat);
        let old = inner.offline_play.lock().unwrap().replace(play);
        if let Some(old) = old {
            old.player.stop();
        }
        Ok(count)
    }

    /// How long since audio last reached the output, in ms (u64::MAX if it
    /// never has): while the player says it plays, a long gap is silence.
    pub fn audio_idle_ms(&self) -> u64 {
        equalizer::audio_idle_ms().unwrap_or(u64::MAX)
    }

    /// Whether this phone's player is playing, as its last event said.
    pub fn is_playing(&self) -> bool {
        self.inner.playing.load(Ordering::Relaxed)
    }

    /// Whether what plays here is songs on the phone, with no connection.
    pub fn playing_offline(&self) -> bool {
        self.inner.offline_play().is_some()
    }
    // --------------------------------------------------------- social --

    /// What friends play or played last (the desktop client's buddy list),
    /// newest first, kept a minute unless `refresh`. An error means the
    /// list is not reachable from this client: the UI hides it.
    pub async fn friend_activity(&self, refresh: bool) -> Result<Vec<social::FriendActivity>, CoreError> {
        let session = self.inner.live_session().await?;
        social::friend_activity(&session, refresh).await.map_err(|error| {
            log::warn!("friend activity: {error:#}");
            web_error(error)
        })
    }

    /// The Jam this account is in, None when it is in none.
    pub async fn jam_current(&self) -> Result<Option<social::JamSession>, CoreError> {
        let session = self.inner.live_session().await?;
        social::jam_current(&session).await.map_err(jam_error)
    }

    /// Starts a Jam playing on this phone (or answers the one going).
    pub async fn jam_start(&self) -> Result<social::JamSession, CoreError> {
        let session = self.inner.live_session().await?;
        social::jam_start(&session).await.map_err(jam_error)
    }

    /// Joins the Jam of a pasted link (open.spotify.com/socialsession/...,
    /// spotify.link/...) or bare token.
    pub async fn jam_join(&self, link: String) -> Result<social::JamSession, CoreError> {
        let session = self.inner.live_session().await?;
        social::jam_join(&session, &link).await.map_err(jam_error)
    }

    /// Leaves the Jam, or ends it for everyone when this account started it.
    pub async fn jam_leave(&self) -> Result<(), CoreError> {
        let session = self.inner.live_session().await?;
        social::jam_leave(&session).await.map_err(jam_error)
    }

    /// Adds a song to the Jam's queue, wherever the Jam plays.
    pub async fn jam_queue(&self, track_uri: String) -> Result<(), CoreError> {
        let session = self.inner.live_session().await?;
        match social::jam_target(&session) {
            Some(social::JamQueue::Here) => self.add_to_queue(track_uri).await,
            Some(social::JamQueue::Device(id)) => {
                social::jam_queue_on(&session, &id, &track_uri).await.map_err(jam_error)
            }
            None => Err(CoreError::Web("não deu para achar onde a Jam toca".into())),
        }
    }

    // ------------------------------------------------- other devices --

    /// The account's devices: those online in the Connect cluster the
    /// session keeps, plus the idle ones the Web API lists.
    pub async fn devices(&self) -> Result<Vec<Device>, CoreError> {
        let session = self.inner.live_session().await?;
        let known = remote::session_devices(&session).unwrap_or_default();
        // The cluster lists only devices online in Connect right now; idle
        // speakers and computers come from the Web API (one request, only
        // when the devices sheet opens). Either alone still answers.
        let listed = match remote::devices(&session, &self.inner.web.player_tokens().await).await {
            Ok(listed) => listed,
            Err(error) if !known.is_empty() => {
                log::info!("devices from the cluster only: {error}");
                Vec::new()
            }
            Err(error) => return Err(web_error(error)),
        };
        let mut devices = known;
        for device in listed {
            let same = devices.iter().any(|d| d.id == device.id || d.name == device.name);
            if !same {
                devices.push(device);
            }
        }
        Ok(devices)
    }

    /// Waits until the Connect cluster changes after version [seen], or
    /// [timeout_ms] passes, and returns the version to pass next time.
    /// Following another device this way wakes nothing between its changes.
    pub async fn await_remote_change(&self, seen: u64, timeout_ms: u32) -> u64 {
        let wait = librespot_connect::cluster_cache::changed(seen);
        tokio::time::timeout(std::time::Duration::from_millis(timeout_ms.into()), wait)
            .await
            .unwrap_or(seen)
    }

    /// What is playing on any device; None when nothing is. Read from the
    /// cluster, so polling it costs no Web API quota.
    pub async fn remote_state(&self) -> Result<Option<RemoteState>, CoreError> {
        let session = self.inner.live_session().await?;
        if let Some(state) = remote::session_state(&session).await {
            return Ok(state);
        }
        remote::state(&session, &self.inner.web.player_tokens().await).await.map_err(web_error)
    }

    /// Move playback to another device (or back to this phone).
    pub async fn transfer(&self, device_id: String, play: bool) -> Result<(), CoreError> {
        let session = self.inner.live_session().await?;
        if let Some(Ok(())) = remote::session_transfer(&session, &device_id).await {
            return Ok(());
        }
        remote::transfer(&self.inner.web.player_tokens().await, &device_id, play).await.map_err(web_error)
    }

    /// What plays next on the device playing elsewhere.
    /// The songs before and after the one playing on the other device, so a
    /// skip there can show its cover at once. Empty before the first cluster.
    pub async fn remote_neighbours(&self) -> Result<Vec<Option<Track>>, CoreError> {
        let Some((previous, next)) = remote::session_neighbours() else {
            return Ok(vec![None, None]);
        };
        let uris: Vec<String> = previous.iter().chain(next.iter()).cloned().collect();
        let known: HashMap<String, Track> =
            self.tracks_info(uris).await?.into_iter().map(|t| (t.uri.clone(), t)).collect();
        Ok(vec![
            previous.and_then(|uri| known.get(&uri).cloned()),
            next.and_then(|uri| known.get(&uri).cloned()),
        ])
    }

    pub async fn remote_queue(&self) -> Result<Vec<Track>, CoreError> {
        let session = self.inner.live_session().await?;
        if let Some(queue) = remote::session_queue() {
            let uris: Vec<String> = queue.iter().map(|(uri, _)| uri.clone()).collect();
            let adders: HashMap<String, String> =
                queue.into_iter().filter_map(|(uri, by)| Some((uri, by?))).collect();
            let mut tracks = session_reads::tracks(&session, &uris).await;
            for track in &mut tracks {
                if let Some(by) = adders.get(&track.uri) {
                    track.added_by = Some(by.clone());
                }
            }
            return Ok(tracks);
        }
        remote::queue(&self.inner.web.player_tokens().await).await.map_err(web_error)
    }

    /// Control the device that is playing: through spclient like Spotify's
    /// apps, the Web API when that is not possible.
    pub async fn remote_command(&self, command: RemoteCommand) -> Result<(), CoreError> {
        let session = self.inner.live_session().await?;
        if let Some(Ok(())) = remote::session_command(&session, &command).await {
            return Ok(());
        }
        remote::command(&self.inner.web.player_tokens().await, command).await.map_err(web_error)
    }
}

impl Inner {
    /// A sign-in still waiting (the browser closed before Spotify answered,
    /// or never opened) kept the redirect port for ten minutes, and signing
    /// in again failed as if another app held it: a new one ends the old
    /// and takes its port over.
    fn begin(&self, target: LoginTarget, grant: auth::Grant) -> Result<String, CoreError> {
        if let Some(abort) = self.login_abort.lock().unwrap().take() {
            let _ = abort.send(());
        }
        let held = self
            .login_listener
            .lock()
            .unwrap()
            .upgrade()
            .filter(|listener| listener.local_addr().is_ok_and(|address| address.port() == grant.port));
        let listener = match held {
            Some(listener) => listener,
            None => Arc::new(auth::listen(&grant).map_err(|e| CoreError::Login(format!("{e:#}")))?),
        };
        *self.login_listener.lock().unwrap() = Arc::downgrade(&listener);
        let flow = auth::begin(&grant);
        let url = flow.url.clone();
        *self.pending_login.lock().unwrap() = Some(PendingLogin {
            target,
            grant,
            flow,
            listener,
        });
        Ok(url)
    }

    /// Wait for the redirect of the pending sign-in `expected` matches and
    /// trade its code for a token.
    async fn finish(
        &self,
        expected: impl Fn(&LoginTarget) -> bool,
    ) -> Result<auth::TokenResponse, CoreError> {
        let pending = self
            .pending_login
            .lock()
            .unwrap()
            .take()
            .filter(|p| expected(&p.target))
            .ok_or_else(|| CoreError::Login("nenhum login em andamento".into()))?;
        let (abort, aborted) = tokio::sync::oneshot::channel();
        *self.login_abort.lock().unwrap() = Some(abort);
        let code = tokio::select! {
            biased;
            _ = aborted => Err(CoreError::Login(LOGIN_REPLACED.into())),
            code = auth::wait_for_code(&pending.listener, &pending.flow) => {
                code.map_err(|e| CoreError::Login(format!("{e:#}")))
            }
        }?;
        drop(pending.listener);
        auth::exchange_code(&pending.grant, &pending.flow, &code)
            .await
            .map_err(|e| CoreError::Login(format!("{e:#}")))
    }

    fn cache(&self) -> Result<Cache, CoreError> {
        if let Some(cache) = self.cache.get() {
            return Ok(cache.clone());
        }
        let credentials = self.cache_dir.join("credentials");
        let audio = self.cache_dir.join("audio");
        // Built with no limit, the kept songs pinned, then limited: pruning to
        // the limit passes the kept songs by.
        let cache = Cache::new(Some(credentials), None, Some(audio), Some(u64::MAX))
            .map_err(|e| CoreError::Session(e.to_string()))?
            .with_data_dir(self.offline.data_dir());
        cache.set_pinned(self.offline.kept_files());
        if let Err(e) = cache.set_size_limit(self.offline.limit()) {
            log::warn!("audio cache not pruned: {e}");
        }
        Ok(self.cache.get_or_init(|| cache).clone())
    }

    /// What streams now: the choice, or what Auto picks for the network.
    fn stream_quality(&self) -> AudioQuality {
        self.quality.lock().unwrap().streaming(self.metered.load(Ordering::Relaxed))
    }

    /// The players load the next songs at the quality streaming now.
    fn apply_quality(&self) {
        let bitrate = self.stream_quality().bitrate();
        let _ = self.with_online_player(|player| player.set_bitrate(bitrate));
        if let Some(play) = self.offline_play() {
            play.player.set_bitrate(bitrate);
        }
    }

    /// A player on `session`, its sound through the volume levels and the
    /// equalizer, its events forwarded to Kotlin.
    fn build_player(self: &Arc<Self>, session: &Session) -> Result<Arc<Player>, CoreError> {
        let backend = audio_backend::find(None)
            .ok_or_else(|| CoreError::Playback("nenhuma saída de áudio".into()))?;
        let mixer = NexfyMixer::new(self.levels.clone());
        let equalizer = self.equalizer.clone();
        let pulse = self.pulse.clone();
        let player = Player::new(
            sound::player_config(self.stream_quality(), &self.levels),
            session.clone(),
            mixer.get_soft_volume(),
            move || {
                let equalized = Box::new(equalizer::EqSink::new(backend(None, AudioFormat::default()), equalizer));
                Box::new(pulse::PulseSink::new(equalized, pulse))
            },
        );
        tokio::spawn(run_events(Arc::downgrade(self), player.get_player_event_channel()));
        Ok(player)
    }

    /// What a session that never connects needs to judge availability as it
    /// did online, kept while the session is up.
    fn save_account(&self, session: &Session) {
        let country = session.country();
        if country.is_empty() {
            return;
        }
        let account = serde_json::json!({
            "username": session.username(),
            "country": country,
            "catalogue": session.get_user_attribute("catalogue"),
        });
        let _ = crate::write_whole(self.cache_dir.join("account.json"), account.to_string());
    }

    /// A session that never connects, for playing songs on the phone: the
    /// account as it was last online, and marked down so that songs'
    /// metadata comes from the cache without trying the network.
    fn offline_session(&self) -> Result<Session, CoreError> {
        let session = self.new_session()?;
        let account = std::fs::read(self.cache_dir.join("account.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok());
        if let Some(account) = account {
            if let Some(name) = account["username"].as_str() {
                session.set_username(name);
            }
            if let Some(country) = account["country"].as_str() {
                session.set_country(country);
            }
            if let Some(catalogue) = account["catalogue"].as_str() {
                session.set_user_attribute("catalogue", catalogue);
            }
        }
        session.shutdown();
        Ok(session)
    }

    fn offline_play(&self) -> Option<Arc<offline_play::OfflinePlay>> {
        self.offline_play.lock().unwrap().clone()
    }

    /// Pin the kept songs whose files are known; the cache may not exist yet,
    /// and then it pins them as it is built.
    fn pin_kept(&self) {
        if let Some(cache) = self.cache.get() {
            cache.set_pinned(self.offline.kept_files());
        }
    }

    /// Back online with playback started anew: the offline player stops.
    fn stop_offline(&self) {
        let play = self.offline_play.lock().unwrap().take();
        if let Some(play) = play {
            play.player.stop();
        }
    }

    fn emit(&self, event: CoreEvent) {
        let listener = self.listener.lock().unwrap().clone();
        if let Some(listener) = listener {
            listener.on_event(event);
        }
    }

    fn update_queue(&self, change: impl FnOnce(&mut QueueState)) {
        let queue = {
            let mut queue = self.queue.lock().unwrap();
            change(&mut queue);
            queue.clone()
        };
        self.emit(CoreEvent::QueueChanged { queue });
    }

    /// Load options keeping the current repeat mode.
    fn load_options(&self, playing_track: Option<PlayingTrack>, shuffle: bool) -> LoadRequestOptions {
        let repeat = self.queue.lock().unwrap().repeat;
        LoadRequestOptions {
            start_playing: true,
            seek_to: 0,
            context_options: Some(LoadContextOptions::Options(Options {
                shuffle,
                repeat: repeat == RepeatMode::All,
                repeat_track: repeat == RepeatMode::One,
            })),
            playing_track,
        }
    }

    async fn load(&self, request: LoadRequest) -> Result<(), CoreError> {
        self.ensure_session().await?;
        self.stop_offline();
        if let Some(session) = self.with_session(Session::clone) {
            self.save_account(&session);
        }
        self.with_spirc(|spirc| spirc.activate().and_then(|_| spirc.load(request)))
    }

    /// A new, not yet connected session: Spirc signs it in itself.
    /// librespot does not reconnect a dropped session, so each connection
    /// gets a fresh one.
    fn new_session(&self) -> Result<Session, CoreError> {
        // Our token comes from the desktop (keymaster) client; the session
        // must use the same id or login5 rejects it.
        let defaults = SessionConfig::default();
        let config = SessionConfig {
            client_id: auth::PLAYBACK_CLIENT_ID.to_owned(),
            device_id: self.device_id(&defaults.device_id),
            ..defaults
        };
        Ok(Session::new(config, Some(self.cache()?)))
    }

    /// This phone's Connect id, kept across sessions: librespot makes a new
    /// one each time, and Spotify listed every reconnect as another device
    /// with the same name until the old ones expired.
    fn device_id(&self, fresh: &str) -> String {
        let path = self.cache_dir.join("device_id");
        if let Some(id) = std::fs::read_to_string(&path).ok().map(|s| s.trim().to_owned()).filter(|s| !s.is_empty()) {
            return id;
        }
        if let Err(e) = crate::write_whole(&path, fresh) {
            log::warn!("device id not kept: {e}");
        }
        fresh.to_owned()
    }

    /// The reusable credential librespot stored at sign-in.
    fn stored_credentials(&self) -> Result<Credentials, CoreError> {
        self.cache()?
            .credentials()
            .ok_or_else(|| CoreError::Session("credencial salva não encontrada".into()))
    }

    /// Sign `session` in with `credentials` (storing a reusable credential)
    /// and register this phone as a Connect device driving `player`.
    async fn start_spirc(
        &self,
        session: &Session,
        player: Arc<Player>,
        credentials: Credentials,
    ) -> Result<Arc<Spirc>, CoreError> {
        let config = ConnectConfig {
            name: self.device_name.clone(),
            device_type: DeviceType::Smartphone,
            initial_volume: u16::MAX,
            emit_set_queue_events: true,
            ..ConnectConfig::default()
        };
        let mixer: Arc<dyn Mixer> = Arc::new(NexfyMixer::new(self.levels.clone()));
        let (spirc, task) = Spirc::new(config, session.clone(), credentials, player, mixer)
            .await
            .map_err(|e| CoreError::Session(e.to_string()))?;
        tokio::spawn(task);
        Ok(Arc::new(spirc))
    }

    /// Open the session, player and Connect device. Without [replace], an
    /// existing connection is kept: at launch several callers (the
    /// activity, the service, the first screens) each saw "not connected",
    /// and every one built its own player and audio output, left running
    /// beside the one kept. With it (a new sign-in) the old one is shut down.
    async fn connect(self: &Arc<Self>, credentials: Credentials, replace: bool) -> Result<String, CoreError> {
        let _turn = self.reconnecting.lock().await;
        let old = match self.connected.lock().unwrap().as_ref() {
            Some(connected) if !replace => return Ok(connected.session.username()),
            Some(connected) => Some(connected.spirc.clone()),
            None => None,
        };
        let replacing = old.is_some();
        if let Some(spirc) = old {
            let _ = spirc.shutdown();
        }
        let started = async {
            let session = self.new_session()?;
            let player = self.build_player(&session)?;
            let spirc = self.start_spirc(&session, player.clone(), credentials).await?;
            Ok::<_, CoreError>((session, player, spirc))
        }
        .await;
        let (session, player, spirc) = match started {
            Ok(started) => started,
            Err(error) => {
                if replacing {
                    self.drop_stale_session();
                }
                return Err(error);
            }
        };
        self.save_account(&session);

        let username = session.username();
        *self.connected.lock().unwrap() = Some(Connected { session, player, spirc });
        log::info!("connected as {username}, Connect device \"{}\"", self.device_name);
        Ok(username)
    }

    /// Replace a session the server closed (backgrounded app, Wi-Fi power
    /// saving) before using it. The Connect device is registered again on
    /// the new session and what was playing resumes where it was.
    async fn ensure_session(&self) -> Result<(), CoreError> {
        if self.session_alive()? {
            return Ok(());
        }
        let _turn = self.reconnecting.lock().await;
        // Someone else may have reconnected while this call waited.
        let old_spirc = {
            let connected = self.connected.lock().unwrap();
            let connected = connected
                .as_ref()
                .ok_or_else(|| CoreError::Session("não conectado".into()))?;
            if !connected.session.is_invalid() {
                return Ok(());
            }
            connected.spirc.clone()
        };
        log::warn!("session closed by the server, reconnecting");
        let snapshot = old_spirc.disconnected_playback();
        self.replace_session(old_spirc, snapshot).await.map(|_| ())
    }

    /// Whether the song here has been paused long enough for Android to have
    /// frozen the app: Media3 keeps a paused service in the foreground for
    /// ten minutes, and frozen, the app answers none of Spotify's pings.
    fn paused_long(&self) -> bool {
        self.paused_at.lock().unwrap().is_some_and(|at| at.elapsed() >= PAUSED_LONG)
    }

    /// Replace the session even though it looks alive, carrying the playback
    /// over. Frozen in the background, the app answered no pings, the server
    /// dropped the session, and librespot had not noticed: the first command
    /// after waking went nowhere, and the rest of the paused song could not
    /// stream. Returns whether a song came along.
    async fn renew_session(&self) -> Result<bool, CoreError> {
        let _turn = self.reconnecting.lock().await;
        let old_spirc = self
            .connected
            .lock()
            .unwrap()
            .as_ref()
            .map(|connected| connected.spirc.clone())
            .ok_or_else(|| CoreError::Session("não conectado".into()))?;
        // Asked of the old Connect device, which still runs here with its
        // session gone; not waited on for long. Its loop ends with the
        // session it listens on, and it then answers nothing: the playback
        // it kept on the way out is what carries the song over.
        let snapshot = tokio::time::timeout(std::time::Duration::from_secs(2), old_spirc.playback_snapshot())
            .await
            .ok()
            .flatten()
            .or_else(|| old_spirc.disconnected_playback());
        log::info!("renewing the session after a long pause (song carried over: {})", snapshot.is_some());
        let restored = self.replace_session(old_spirc, snapshot).await?;
        // A fresh session: the pause counts from now, or a resume right after
        // waking would renew it again.
        if let Some(at) = self.paused_at.lock().unwrap().as_mut() {
            *at = std::time::Instant::now();
        }
        Ok(restored)
    }

    /// A new session and Connect device for the same player, and the song
    /// that was here restored on it. Returns whether there was one.
    async fn replace_session(
        &self,
        old_spirc: Arc<Spirc>,
        snapshot: Option<Arc<librespot_connect::PlaybackSnapshot>>,
    ) -> Result<bool, CoreError> {
        let player = self
            .connected
            .lock()
            .unwrap()
            .as_ref()
            .map(|connected| connected.player.clone())
            .ok_or_else(|| CoreError::Session("não conectado".into()))?;
        let _ = old_spirc.shutdown();
        let started = async {
            let session = self.new_session()?;
            player.set_session(session.clone());
            let spirc = self.start_spirc(&session, player, self.stored_credentials()?).await?;
            Ok::<_, CoreError>((session, spirc))
        }
        .await;
        let (session, spirc) = match started {
            Ok(started) => started,
            Err(error) => {
                self.drop_stale_session();
                return Err(error);
            }
        };
        let restored = match snapshot {
            Some(snapshot) => match spirc.restore_playback(snapshot) {
                Ok(()) => true,
                Err(error) => {
                    log::warn!("could not restore playback: {error}");
                    false
                }
            },
            None => false,
        };
        if let Some(connected) = self.connected.lock().unwrap().as_mut() {
            connected.session = session;
            connected.spirc = spirc;
        }
        self.orphaned.store(!restored && self.loaded.load(Ordering::Relaxed), Ordering::Relaxed);
        Ok(restored)
    }

    /// The Connect device kept here was shut down and no new one came up
    /// (the network failed midway). Its session can still look alive, after
    /// a renewal or a new sign-in: every command then went to the dead
    /// device and failed, and nothing reconnected until the app restarted.
    /// Marked down, the next use reconnects.
    fn drop_stale_session(&self) {
        if let Some(connected) = self.connected.lock().unwrap().as_ref() {
            connected.session.shutdown();
        }
    }

    /// Reconnect a session that dropped with a song in the player, and put
    /// the song back where it was, paused if it was paused. Retries with
    /// growing pauses while the network is away; [NexfyCore::network_back]
    /// tries at once when it returns.
    fn heal(this: Weak<Self>) {
        match this.upgrade() {
            Some(inner) if !inner.healing.swap(true, Ordering::AcqRel) => {}
            _ => return,
        }
        tokio::spawn(async move {
            for wait in [1u64, 2, 4, 8, 15, 30, 30, 60, 60, 120] {
                tokio::time::sleep(std::time::Duration::from_secs(wait)).await;
                let Some(inner) = this.upgrade() else { return };
                // Gone already (network_back, a tap), or a disconnect asked
                // for: a transfer to another device leaves no song behind.
                let dropped = inner.connected.lock().unwrap().as_ref().is_some_and(|connected| {
                    connected.session.is_invalid() && connected.spirc.disconnected_playback().is_some()
                });
                if !dropped {
                    break;
                }
                match inner.ensure_session().await {
                    Ok(()) => {
                        log::info!("session back after a drop");
                        break;
                    }
                    Err(error) => log::info!("session still down: {error}"),
                }
            }
            if let Some(inner) = this.upgrade() {
                inner.healing.store(false, Ordering::Release);
            }
        });
    }

    /// Whether the session is up; an error when there is none at all.
    fn session_alive(&self) -> Result<bool, CoreError> {
        let connected = self.connected.lock().unwrap();
        let connected = connected
            .as_ref()
            .ok_or_else(|| CoreError::Session("não conectado".into()))?;
        Ok(!connected.session.is_invalid())
    }

    fn with_spirc(&self, action: impl FnOnce(&Spirc) -> Result<(), LibrespotError>) -> Result<(), CoreError> {
        let spirc = self
            .connected
            .lock()
            .unwrap()
            .as_ref()
            .map(|connected| connected.spirc.clone())
            .ok_or_else(|| CoreError::Playback("não conectado".into()))?;
        action(&spirc).map_err(|e| CoreError::Playback(e.to_string()))
    }

    /// A connected session, reconnecting first if it dropped.
    async fn live_session(&self) -> Result<Session, CoreError> {
        // Offline, no wait for a sign-in that cannot come: the callers fall
        // back to what they kept.
        if self.web.is_offline() {
            return Err(CoreError::Web("sem conexão com a internet".into()));
        }
        // Signed out, no saved login is on its way: waiting for one held every
        // screen on its placeholders for ten seconds before it said so.
        if self.connected.lock().unwrap().is_none() && self.cache()?.credentials().is_none() {
            return Err(CoreError::Session("não conectado".into()));
        }
        // At launch the screens ask before the saved login reconnects:
        // wait for it briefly rather than fall back to the Web API.
        for _ in 0..40 {
            if self.connected.lock().unwrap().is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        }
        self.ensure_session().await?;
        self.with_session(Session::clone)
            .ok_or_else(|| CoreError::Session("não conectado".into()))
    }

    /// The player playing here: the offline one while it plays.
    fn with_player(&self, action: impl FnOnce(&Player)) -> Result<(), CoreError> {
        if let Some(play) = self.offline_play() {
            action(&play.player);
            return Ok(());
        }
        self.with_online_player(action)
    }

    fn with_online_player(&self, action: impl FnOnce(&Player)) -> Result<(), CoreError> {
        let connected = self.connected.lock().unwrap();
        let connected = connected
            .as_ref()
            .ok_or_else(|| CoreError::Playback("não conectado".into()))?;
        action(&connected.player);
        Ok(())
    }

    fn with_session<T>(&self, action: impl FnOnce(&Session) -> T) -> Option<T> {
        self.connected
            .lock()
            .unwrap()
            .as_ref()
            .map(|connected| action(&connected.session))
    }

}

/// How many upcoming and past queue entries Kotlin gets.
const QUEUE_AHEAD: usize = 100;
/// A pause this long may have outlasted the foreground service: see [Inner::paused_long].
const PAUSED_LONG: std::time::Duration = std::time::Duration::from_secs(9 * 60);
const QUEUE_BEHIND: usize = 20;

/// A song Spirc can move to: not a placeholder, not one it marked unplayable.
fn playable_entry(track: &QueueTrack) -> bool {
    !track.uri.starts_with("spotify:delimiter") && track.provider != "unavailable"
}

fn entry(track: QueueTrack) -> QueueEntry {
    QueueEntry {
        // Spotify's own queue ("Na fila") reports this provider.
        queued: track.provider == "queue",
        uri: track.uri,
        added_by: track.added_by,
    }
}

/// Forward librespot's player and Connect events to Kotlin. Spirc drives
/// the queue itself (next track, autoplay, remote commands).
/// Reads the new releases over the session and keeps them for [`Core::new_releases`].
async fn read_releases(inner: &Arc<Inner>) -> Result<Vec<Album>, CoreError> {
    let web = &inner.web;
    let mut ids: Vec<String> = web.top_artists(false).await.map(|artists| artists.into_iter().map(|a| a.id).collect()).unwrap_or_default();
    if let Ok(recent) = web.recently_played(false).await {
        for play in recent {
            for id in play.track.artist_ids {
                if !ids.contains(&id) {
                    ids.push(id);
                }
            }
        }
    }
    if ids.len() < 8 {
        // The Web API could not say who the user listens to: the artists of
        // the songs the app knows (the queue and playlists opened) instead.
        let cache = inner.track_cache.lock().unwrap();
        let mut counts: HashMap<&String, usize> = HashMap::new();
        for id in cache.values().flat_map(|track| track.artist_ids.iter()) {
            *counts.entry(id).or_default() += 1;
        }
        let mut known: Vec<(&String, usize)> = counts.into_iter().collect();
        known.sort_by(|a, b| b.1.cmp(&a.1));
        for (id, _) in known.into_iter().take(30) {
            if !ids.contains(id) {
                ids.push(id.clone());
            }
        }
    }
    let session = inner.live_session().await?;
    let albums = session_reads::releases(&session, &ids, 90, 20).await;
    if !albums.is_empty() {
        web.save_local("session:releases", &albums);
    }
    Ok(albums)
}

async fn run_events(inner: Weak<Inner>, mut events: PlayerEventChannel) {
    while let Some(event) = events.recv().await {
        let Some(inner) = inner.upgrade() else { break };
        match event {
            PlayerEvent::TrackChanged { audio_item } => inner.emit(CoreEvent::TrackChanged {
                track: track_info(&audio_item),
            }),
            PlayerEvent::Playing { position_ms, .. } => {
                inner.loaded.store(true, Ordering::Relaxed);
                inner.playing.store(true, Ordering::Relaxed);
                *inner.paused_at.lock().unwrap() = None;
                inner.emit(CoreEvent::Playing { position_ms });
            }
            PlayerEvent::Paused { position_ms, .. } => {
                inner.loaded.store(true, Ordering::Relaxed);
                inner.playing.store(false, Ordering::Relaxed);
                inner.paused_at.lock().unwrap().get_or_insert_with(std::time::Instant::now);
                inner.emit(CoreEvent::Paused { position_ms });
            }
            PlayerEvent::Seeked { position_ms, .. }
            | PlayerEvent::PositionCorrection { position_ms, .. } => {
                inner.emit(if inner.playing.load(Ordering::Relaxed) {
                    CoreEvent::Playing { position_ms }
                } else {
                    CoreEvent::Paused { position_ms }
                })
            }
            PlayerEvent::Loading { .. } => {
                inner.orphaned.store(false, Ordering::Relaxed);
                inner.emit(CoreEvent::Loading)
            }
            PlayerEvent::Stopped { .. } => {
                inner.orphaned.store(false, Ordering::Relaxed);
                inner.loaded.store(false, Ordering::Relaxed);
                inner.playing.store(false, Ordering::Relaxed);
                inner.emit(CoreEvent::Stopped);
            }
            PlayerEvent::Unavailable { track_id, .. } => inner.emit(CoreEvent::Error {
                message: match track_id {
                    // Most often one hosted outside Spotify, which librespot cannot stream.
                    SpotifyUri::Episode { .. } => format!("episódio indisponível no Nexfy: {}", track_id.to_uri()),
                    _ => format!("faixa indisponível: {}", track_id.to_uri()),
                },
            }),
            PlayerEvent::SetQueue {
                context_uri,
                current_track,
                next_tracks,
                prev_tracks,
            } => inner.update_queue(|queue| {
                queue.context_uri = Some(context_uri).filter(|uri| !uri.is_empty());
                let current_uri = current_track.as_ref().map(|track| track.uri.clone());
                queue.current = current_track.map(entry);
                // With repeat on, librespot fills the queue by going round the
                // context again: stop where it comes back to this song, so a lone
                // song shows alone instead of a hundred copies of itself.
                // Spirc's list holds placeholders (the end of a context) and songs
                // it will skip: shown, the screens offered a next song that the
                // skip never reached, and the current one came back.
                queue.next = next_tracks
                    .into_iter()
                    .filter(playable_entry)
                    .take(QUEUE_AHEAD)
                    .map(entry)
                    .take_while(|next| Some(&next.uri) != current_uri.as_ref())
                    .collect();
                let prev_tracks: Vec<QueueTrack> = prev_tracks.into_iter().filter(playable_entry).collect();
                let skip = prev_tracks.len().saturating_sub(QUEUE_BEHIND);
                queue.previous = prev_tracks.into_iter().skip(skip).map(entry).collect();
            }),
            PlayerEvent::ShuffleChanged { shuffle } => inner.update_queue(|queue| queue.shuffle = shuffle),
            PlayerEvent::RepeatChanged { context, track } => inner.update_queue(|queue| {
                queue.repeat = if track {
                    RepeatMode::One
                } else if context {
                    RepeatMode::All
                } else {
                    RepeatMode::Off
                }
            }),
            // A session that drops with a song in the player comes back on its
            // own; one that drops idle waits for its next use, as before.
            PlayerEvent::SessionDisconnected { .. } => Inner::heal(Arc::downgrade(&inner)),
            _ => {}
        }
    }
}

fn track_info(item: &AudioItem) -> TrackInfo {
    let (artists, album) = match &item.unique_fields {
        UniqueFields::Track { artists, album, .. } => (
            artists
                .iter()
                .map(|artist| artist.name.as_str())
                .collect::<Vec<_>>()
                .join(", "),
            album.clone(),
        ),
        UniqueFields::Episode { show_name, .. } => (show_name.clone(), String::new()),
        UniqueFields::Local { artists, album, .. } => (
            artists.clone().unwrap_or_default(),
            album.clone().unwrap_or_default(),
        ),
    };
    TrackInfo {
        uri: item.uri.clone(),
        title: item.name.clone(),
        artists,
        album,
        cover_url: item
            .covers
            .iter()
            .max_by_key(|cover| cover.width)
            .map(|cover| cover.url.clone()),
        duration_ms: item.duration_ms,
    }
}

fn parse_track(input: &str) -> Result<SpotifyUri, CoreError> {
    let input = input.trim();
    let id = if let Some(rest) = input.strip_prefix("spotify:track:") {
        rest
    } else if let Some(rest) = input.split("/track/").nth(1) {
        rest.split(['?', '/']).next().unwrap_or(rest)
    } else {
        input
    };
    let id = SpotifyId::from_base62(id)
        .map_err(|_| CoreError::Playback(format!("faixa inválida: {input}")))?;
    Ok(SpotifyUri::Track { id })
}

/// Most songs whose metadata is kept for the queue; past it the cache starts over.
const TRACK_CACHE_MAX: usize = 20_000;

/// Queue metadata kept on disk, so the queue shows complete right after a restart.
fn load_track_cache(dir: &std::path::Path) -> HashMap<String, Track> {
    std::fs::read(dir.join("tracks.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn save_track_cache(dir: &std::path::Path, cache: &HashMap<String, Track>) {
    if let Ok(json) = serde_json::to_vec(cache) {
        let _ = crate::write_whole(dir.join("tracks.json"), json);
    }
}

#[cfg(test)]
mod write_tests {
    #[test]
    fn write_whole_replaces_and_leaves_no_temporary() {
        let dir = std::env::temp_dir().join(format!("nexfy-write-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("grant.json");
        super::write_whole(&file, "old").unwrap();
        super::write_whole(&file, "new").unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "new");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn core(name: &str) -> Arc<NexfyCore> {
        let dir = std::env::temp_dir().join(format!("nexfy-core-{name}-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        NexfyCore::new(dir.to_string_lossy().into_owned(), "test".into())
    }

    /// A web grant on a port nothing else uses.
    fn grant() -> auth::Grant {
        let mut grant = auth::Grant::web("test");
        grant.port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        grant
    }

    #[tokio::test]
    async fn a_sign_in_never_waited_on_does_not_hold_the_port() {
        let core = core("unwaited");
        let grant = grant();
        core.inner.begin(LoginTarget::Web(WebApp::Personal), grant.clone()).unwrap();
        // The browser never opened: the next try finds the port held by the first.
        core.inner.begin(LoginTarget::Web(WebApp::Personal), grant).unwrap();
    }

    #[tokio::test]
    async fn a_new_sign_in_ends_the_one_still_waiting() {
        let core = core("waiting");
        let grant = grant();
        let inner = core.inner.clone();
        inner.begin(LoginTarget::Web(WebApp::Personal), grant.clone()).unwrap();
        let waiting = tokio::spawn({
            let inner = inner.clone();
            async move { inner.finish(|_| true).await }
        });
        tokio::time::sleep(Duration::from_millis(100)).await;
        // The browser was closed before Spotify answered; the user signs in again.
        inner.begin(LoginTarget::Web(WebApp::Personal), grant).unwrap();
        let first = tokio::time::timeout(Duration::from_secs(3), waiting).await.unwrap().unwrap();
        assert!(matches!(first, Err(CoreError::Login(message)) if message == LOGIN_REPLACED));
        assert!(inner.pending_login.lock().unwrap().is_some(), "the new sign-in is ready to be waited on");
    }
}
