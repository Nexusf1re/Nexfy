//! Spotify Web API: profile, library, playlists, albums, artists and search.
//!
//! Two registered apps sign in separately and share the work:
//! - the user's **personal** app has its own rate allowance, but Spotify
//!   denies apps created after November 2024 some data (Spotify-owned
//!   playlists, related artists, playlist search);
//! - the **shared** app (ncspot's) predates that and covers the rest.
//! Requests prefer the personal app and fall back to the shared one when it
//! is missing, refused (403/404) or rate limited.
//!
//! Responses are cached on disk; a failed refresh returns the cached copy.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Result, anyhow, bail};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

use crate::auth;

const API: &str = "https://api.spotify.com/v1";
/// Cap on playlist and album pages followed, so a 10 000-track playlist
/// does not stall the screen.
const MAX_ITEMS: usize = 2000;
const RATE_LIMIT_WAIT: Duration = Duration::from_secs(5);

/// An HTTP client that gives up. Without limits a request made as the
/// network goes away waits for the system's own timeout, minutes, and the
/// screen waiting on it never falls back to the copy it has kept.
pub fn http_client(timeout: Duration) -> reqwest::Client {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(8))
        .timeout(timeout)
        .build()
        .unwrap_or_default()
}

/// A request that got no answer, in words: no network, or one too slow to
/// use. Anything else keeps reqwest's own description.
pub fn net_error(error: reqwest::Error) -> anyhow::Error {
    if error.is_connect() || error.is_timeout() {
        anyhow!("sem conexão com a internet")
    } else {
        error.into()
    }
}

/// A list Spotify cut short (a page refused, often the daily quota): what
/// came, for when a complete read elsewhere fails too.
#[derive(Debug)]
pub struct Cut<T>(pub Vec<T>);

impl<T> std::fmt::Display for Cut<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "o Spotify mandou só parte da lista ({} itens)", self.0.len())
    }
}

impl<T: std::fmt::Debug> std::error::Error for Cut<T> {}

/// Pages after the first of a long list: they change less than the first.
const PAGE_TTL: Duration = Duration::from_secs(3600);

/// Set in the saved time of a cached read the user changed since: read it
/// again before use. The rest is still when it was read, so the reads that
/// take any copy when Spotify does not answer still find it. (Before, the
/// mark was 0 in place of the time, and such a copy looked too old to use.)
const CHANGED: u64 = 1 << 63;

fn is_changed(saved: u64) -> bool {
    saved == 0 || saved & CHANGED != 0
}

/// When a copy was read, whether or not it was marked changed since.
fn read_at(saved: u64) -> u64 {
    saved & !CHANGED
}

/// "13 h", "40 min" or "20 s", for a pause Spotify asked for.
fn pause_label(wait: Duration) -> String {
    let s = wait.as_secs();
    match s {
        3600.. => format!("{} h", (s + 1800) / 3600),
        60.. => format!("{} min", (s + 30) / 60),
        _ => format!("{s} s"),
    }
}

// ---------------------------------------------------------------- models --

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum WebApp {
    Shared,
    Personal,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct WebStatus {
    pub shared_signed_in: bool,
    pub personal_client_id: Option<String>,
    pub personal_signed_in: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, uniffi::Record)]
pub struct Profile {
    pub id: String,
    pub display_name: String,
    pub image_url: Option<String>,
    /// "premium", "free"…
    pub product: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, uniffi::Record)]
pub struct Track {
    pub uri: String,
    pub title: String,
    pub artists: String,
    pub artist_ids: Vec<String>,
    pub album: String,
    pub album_id: Option<String>,
    pub image_url: Option<String>,
    pub duration_ms: u32,
    pub explicit: bool,
    pub playable: bool,
    /// When it was added to the playlist or liked songs (Unix ms), if known.
    pub added_at_ms: Option<i64>,
    /// Spotify user id of who added it to the playlist, if known.
    #[serde(default)]
    pub added_by: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, uniffi::Record)]
pub struct Album {
    pub id: String,
    pub uri: String,
    pub name: String,
    pub artists: String,
    pub image_url: Option<String>,
    pub year: Option<String>,
    pub track_count: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, uniffi::Record)]
pub struct AlbumDetail {
    pub album: Album,
    pub tracks: Vec<Track>,
}

#[derive(Debug, Clone, Serialize, Deserialize, uniffi::Record)]
pub struct Artist {
    pub id: String,
    pub uri: String,
    pub name: String,
    pub image_url: Option<String>,
    pub followers: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, uniffi::Record)]
pub struct ArtistDetail {
    pub artist: Artist,
    pub top_tracks: Vec<Track>,
    pub albums: Vec<Album>,
}

#[derive(Debug, Clone, Serialize, Deserialize, uniffi::Record)]
pub struct Playlist {
    pub id: String,
    pub uri: String,
    pub name: String,
    pub description: String,
    pub owner: String,
    pub owner_id: String,
    pub image_url: Option<String>,
    pub track_count: u32,
    /// How many people saved it; 0 when unknown.
    #[serde(default)]
    pub followers: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, uniffi::Record)]
pub struct PlaylistDetail {
    pub playlist: Playlist,
    pub tracks: Vec<Track>,
}

#[derive(Debug, Clone, Serialize, Deserialize, uniffi::Record)]
pub struct TrackPage {
    pub tracks: Vec<Track>,
    pub total: u32,
    /// Offset of the next page, None at the end.
    pub next_offset: Option<u32>,
}

/// One recent play and the playlist/album it was played from, if any.
#[derive(Debug, Clone, Serialize, Deserialize, uniffi::Record)]
pub struct RecentPlay {
    pub track: Track,
    /// `spotify:playlist:…`, `spotify:album:…`, `spotify:artist:…` or None.
    pub context_uri: Option<String>,
    pub played_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, uniffi::Record)]
pub struct Show {
    pub id: String,
    pub uri: String,
    pub name: String,
    /// Empty when Spotify leaves it out, as its 2026 responses do.
    pub publisher: String,
    pub image_url: Option<String>,
    pub episode_count: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, uniffi::Record)]
pub struct Episode {
    pub uri: String,
    pub id: String,
    pub title: String,
    /// The start of the description, plain text on one line.
    pub description: String,
    pub image_url: Option<String>,
    pub duration_ms: u32,
    /// `2026-03-14`, or only the year or month when that is all Spotify has.
    pub release_date: String,
    /// Where the user stopped; 0 when not started, or when the grant lacks
    /// the playback-position scope.
    pub resume_position_ms: u32,
    pub fully_played: bool,
    /// False when Spotify says it cannot play here (hosted elsewhere, or
    /// not in the user's market).
    pub playable: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, uniffi::Record)]
pub struct ShowDetail {
    pub show: Show,
    /// Newest first.
    pub episodes: Vec<Episode>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, uniffi::Record)]
pub struct SearchResults {
    pub tracks: Vec<Track>,
    pub albums: Vec<Album>,
    pub artists: Vec<Artist>,
    pub playlists: Vec<Playlist>,
}

// ------------------------------------------------------- raw API shapes --

#[derive(Debug, Clone, Deserialize)]
struct Paging<T> {
    #[serde(default = "Vec::new")]
    items: Vec<Option<T>>,
    #[serde(default)]
    total: u32,
    next: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct RawImage {
    url: String,
    width: Option<u32>,
}

#[derive(Debug, Clone, Deserialize)]
struct RawArtistRef {
    id: Option<String>,
    name: String,
}

#[derive(Debug, Clone, Deserialize)]
struct RawAlbum {
    id: Option<String>,
    uri: Option<String>,
    name: String,
    #[serde(default)]
    images: Vec<RawImage>,
    #[serde(default)]
    artists: Vec<RawArtistRef>,
    release_date: Option<String>,
    total_tracks: Option<u32>,
    tracks: Option<Paging<RawTrack>>,
}

#[derive(Debug, Clone, Deserialize)]
struct RawTrack {
    id: Option<String>,
    uri: Option<String>,
    name: String,
    #[serde(default)]
    duration_ms: u32,
    #[serde(default)]
    explicit: bool,
    #[serde(default)]
    artists: Vec<RawArtistRef>,
    album: Option<RawAlbum>,
    is_playable: Option<bool>,
    #[serde(default)]
    is_local: bool,
    #[serde(rename = "type")]
    kind: Option<String>,
}

/// An entry of /me/tracks or /playlists/{id}/items. Spotify renamed
/// `track` to `item` in 2025; accept both.
#[derive(Debug, Deserialize)]
struct SavedTrack {
    #[serde(alias = "track")]
    item: Option<RawTrack>,
    added_at: Option<String>,
    added_by: Option<RawUserRef>,
}

#[derive(Debug, Deserialize)]
struct RawUserRef {
    id: Option<String>,
}

impl SavedTrack {
    fn into_track(self) -> Option<Track> {
        let added_at_ms = self
            .added_at
            .as_deref()
            .and_then(|at| librespot_core::date::Date::from_iso8601(at).ok())
            .map(|date| date.as_timestamp_ms());
        let mut track = self.item?.into_track(None)?;
        track.added_at_ms = added_at_ms;
        track.added_by = self.added_by.and_then(|user| user.id).filter(|id| !id.is_empty());
        Some(track)
    }
}

#[derive(Debug, Deserialize)]
struct SavedAlbum {
    album: RawAlbum,
}

#[derive(Debug, Deserialize)]
struct Count {
    #[serde(default)]
    total: u32,
}

#[derive(Debug, Deserialize)]
struct RawOwner {
    id: String,
    display_name: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawPlaylist {
    id: String,
    uri: String,
    name: String,
    description: Option<String>,
    images: Option<Vec<RawImage>>,
    owner: RawOwner,
    // `tracks` before the 2025 rename, `items` after.
    tracks: Option<Count>,
    items: Option<Count>,
    followers: Option<Count>,
}

#[derive(Debug, Deserialize)]
struct RawArtist {
    id: String,
    uri: String,
    name: String,
    #[serde(default)]
    images: Vec<RawImage>,
    followers: Option<Count>,
}

#[derive(Debug, Deserialize)]
struct RawProfile {
    id: String,
    display_name: Option<String>,
    #[serde(default)]
    images: Vec<RawImage>,
    product: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawContext {
    uri: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawRecentPlay {
    #[serde(alias = "item")]
    track: Option<RawTrack>,
    played_at: Option<String>,
    context: Option<RawContext>,
}

#[derive(Debug, Deserialize)]
struct TopTracks {
    tracks: Vec<RawTrack>,
}

#[derive(Debug, Deserialize)]
struct RawShow {
    id: String,
    uri: String,
    name: String,
    publisher: Option<String>,
    images: Option<Vec<RawImage>>,
    total_episodes: Option<u32>,
}

#[derive(Debug, Deserialize)]
struct SavedShow {
    show: RawShow,
}

#[derive(Debug, Deserialize)]
struct RawResumePoint {
    #[serde(default)]
    fully_played: bool,
    #[serde(default)]
    resume_position_ms: u32,
}

#[derive(Debug, Deserialize)]
struct RawEpisode {
    id: String,
    uri: String,
    name: String,
    description: Option<String>,
    images: Option<Vec<RawImage>>,
    #[serde(default)]
    duration_ms: u32,
    release_date: Option<String>,
    resume_point: Option<RawResumePoint>,
    is_playable: Option<bool>,
    is_externally_hosted: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
struct RawSearch {
    tracks: Option<Paging<RawTrack>>,
    albums: Option<Paging<RawAlbum>>,
    artists: Option<Paging<RawArtist>>,
    playlists: Option<Paging<RawPlaylist>>,
}

/// A medium image for lists: the smallest at least 250 px wide, else the
/// largest. Spotify lists images largest first.
/// Spotify lists images largest first: take the smallest that is still big
/// enough for a card. A missing width counts as too small, so payloads that
/// give none (its show responses) fall through to the first, the largest.
fn pick_image(images: &[RawImage]) -> Option<String> {
    images
        .iter()
        .filter(|image| image.width.unwrap_or(0) >= 250)
        .last()
        .or(images.first())
        .map(|image| image.url.clone())
}

/// Keep the first of each id. Spotify can list a playlist twice (it moved
/// between pages, or sits in a folder), and lists need unique keys.
fn dedupe<T>(items: Vec<T>, id: impl Fn(&T) -> &str) -> Vec<T> {
    let mut seen = std::collections::HashSet::new();
    items
        .into_iter()
        .filter(|item| seen.insert(id(item).to_owned()))
        .collect()
}

fn join_artists(artists: &[RawArtistRef]) -> String {
    artists
        .iter()
        .map(|artist| artist.name.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

impl RawTrack {
    /// None for local files, which the player cannot stream, and for
    /// podcast episodes, which have their own record and show page.
    fn into_track(self, album: Option<&RawAlbum>) -> Option<Track> {
        if self.is_local
            || self.id.is_none()
            || self.kind.as_deref().is_some_and(|kind| kind != "track")
        {
            return None;
        }
        let album = self.album.as_ref().or(album);
        Some(Track {
            uri: self.uri?,
            title: self.name,
            artists: join_artists(&self.artists),
            artist_ids: self.artists.iter().filter_map(|a| a.id.clone()).collect(),
            album: album.map(|a| a.name.clone()).unwrap_or_default(),
            album_id: album.and_then(|a| a.id.clone()),
            image_url: album.and_then(|a| pick_image(&a.images)),
            duration_ms: self.duration_ms,
            explicit: self.explicit,
            playable: self.is_playable.unwrap_or(true),
            added_at_ms: None,
            added_by: None,
        })
    }
}

impl RawAlbum {
    fn to_album(&self) -> Option<Album> {
        Some(Album {
            id: self.id.clone()?,
            uri: self.uri.clone()?,
            name: self.name.clone(),
            artists: join_artists(&self.artists),
            image_url: pick_image(&self.images),
            year: self.release_date.as_ref().map(|date| date.chars().take(4).collect()),
            track_count: self.total_tracks.unwrap_or_default(),
        })
    }
}

impl RawPlaylist {
    fn into_playlist(self) -> Playlist {
        Playlist {
            id: self.id,
            uri: self.uri,
            name: self.name,
            description: self.description.unwrap_or_default(),
            owner: self.owner.display_name.unwrap_or_else(|| self.owner.id.clone()),
            owner_id: self.owner.id,
            image_url: self.images.as_deref().and_then(pick_image),
            track_count: self.items.or(self.tracks).map(|c| c.total).unwrap_or_default(),
            followers: self.followers.map(|c| c.total).unwrap_or_default(),
        }
    }
}

impl RawShow {
    fn into_show(self) -> Show {
        Show {
            id: self.id,
            uri: self.uri,
            name: self.name,
            publisher: self.publisher.unwrap_or_default(),
            image_url: self.images.as_deref().and_then(pick_image),
            episode_count: self.total_episodes.unwrap_or_default(),
        }
    }
}

/// Most characters of an episode description kept for its row.
const DESCRIPTION_CHARS: usize = 220;

/// `text` on one line, cut at a word near `max` characters.
fn short_text(text: &str, max: usize) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.chars().count() <= max {
        return line;
    }
    let cut: String = line.chars().take(max).collect();
    let cut = cut.rsplit_once(' ').map_or(cut.as_str(), |(head, _)| head);
    format!("{}…", cut.trim_end_matches([',', '.', ';', ':']))
}

impl RawEpisode {
    /// Episodes without their own art use the show's.
    fn into_episode(self, show_image: Option<&str>) -> Episode {
        let resume = self.resume_point;
        Episode {
            title: self.name,
            description: short_text(self.description.as_deref().unwrap_or_default(), DESCRIPTION_CHARS),
            image_url: self.images.as_deref().and_then(pick_image).or(show_image.map(str::to_owned)),
            duration_ms: self.duration_ms,
            release_date: self.release_date.unwrap_or_default(),
            resume_position_ms: resume.as_ref().map_or(0, |r| r.resume_position_ms),
            fully_played: resume.is_some_and(|r| r.fully_played),
            playable: self.is_playable.unwrap_or(true) && !self.is_externally_hosted.unwrap_or(false),
            uri: self.uri,
            id: self.id,
        }
    }
}

impl RawArtist {
    fn into_artist(self) -> Artist {
        Artist {
            id: self.id,
            uri: self.uri,
            name: self.name,
            image_url: pick_image(&self.images),
            followers: self.followers.map(|f| f.total).unwrap_or_default(),
        }
    }
}

// ---------------------------------------------------------- tokens --

#[derive(Debug, Default, Serialize, Deserialize)]
struct StoredGrant {
    client_id: String,
    refresh_token: Option<String>,
}

#[derive(Default)]
struct GrantState {
    stored: StoredGrant,
    access: Option<(String, Instant)>,
    /// Spotify asked for a long pause (the daily quota): skip this app until then.
    blocked_until: Option<Instant>,
}

/// Request routing: which app may answer.
#[derive(Clone, Copy)]
enum Route {
    /// Personal first, shared as fallback.
    Personal,
    /// Only the shared app has access (e.g. playlist search).
    Shared,
}

pub struct WebApi {
    dir: PathBuf,
    http: reqwest::Client,
    /// Paths being fetched again in the background.
    revalidating: std::sync::Mutex<std::collections::HashSet<String>>,
    /// How many times [forget](Self::forget) marked a read changed; held
    /// while a fetched copy is written, so a mark cannot fall in between.
    changes: std::sync::Mutex<u64>,
    shared: Mutex<GrantState>,
    personal: Mutex<GrantState>,
    /// The phone has no network: requests fail at once and the cached
    /// copies answer, instead of each waiting out its timeout.
    offline: std::sync::atomic::AtomicBool,
}

impl WebApi {
    pub fn new(cache_dir: &Path) -> Self {
        let dir = cache_dir.join("webapi");
        let _ = std::fs::create_dir_all(dir.join("cache"));
        let load = |name: &str| GrantState {
            stored: std::fs::read(dir.join(name))
                .ok()
                .and_then(|bytes| serde_json::from_slice(&bytes).ok())
                .unwrap_or_default(),
            access: None,
            blocked_until: None,
        };
        let mut shared = load("shared.json");
        shared.stored.client_id = auth::SHARED_WEB_CLIENT_ID.to_owned();
        let personal = load("personal.json");
        Self {
            http: http_client(Duration::from_secs(20)),
            revalidating: Default::default(),
            changes: Default::default(),
            shared: Mutex::new(shared),
            personal: Mutex::new(personal),
            offline: Default::default(),
            dir,
        }
    }

    pub fn set_offline(&self, offline: bool) {
        self.offline.store(offline, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn is_offline(&self) -> bool {
        self.offline.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Forget every cached page; the sign-ins stay.
    pub fn clear_cache(&self) {
        let dir = self.dir.join("cache");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::create_dir_all(&dir);
    }

    fn grant(&self, app: WebApp) -> &Mutex<GrantState> {
        match app {
            WebApp::Shared => &self.shared,
            WebApp::Personal => &self.personal,
        }
    }

    fn save(&self, app: WebApp, stored: &StoredGrant) {
        let name = match app {
            WebApp::Shared => "shared.json",
            WebApp::Personal => "personal.json",
        };
        if let Ok(json) = serde_json::to_vec(stored) {
            let _ = crate::write_whole(self.dir.join(name), json);
        }
    }

    pub async fn status(self: &Arc<Self>) -> WebStatus {
        let shared = self.shared.lock().await;
        let personal = self.personal.lock().await;
        WebStatus {
            shared_signed_in: shared.stored.refresh_token.is_some(),
            personal_client_id: Some(personal.stored.client_id.clone()).filter(|id| !id.is_empty()),
            personal_signed_in: !personal.stored.client_id.is_empty()
                && personal.stored.refresh_token.is_some(),
        }
    }

    /// Set or clear the personal app. A different id drops its sign-in.
    pub async fn set_personal_client_id(self: &Arc<Self>, client_id: Option<String>) {
        let client_id = client_id.map(|id| id.trim().to_owned()).unwrap_or_default();
        let mut personal = self.personal.lock().await;
        if personal.stored.client_id != client_id {
            *personal = GrantState {
                stored: StoredGrant {
                    client_id,
                    refresh_token: None,
                },
                access: None,
                blocked_until: None,
            };
            self.save(WebApp::Personal, &personal.stored);
        }
    }

    pub async fn login_grant(self: &Arc<Self>, app: WebApp) -> Result<auth::Grant> {
        let client_id = self.grant(app).lock().await.stored.client_id.clone();
        if client_id.is_empty() {
            bail!("informe o Client ID do app pessoal primeiro");
        }
        Ok(auth::Grant::web(&client_id))
    }

    pub async fn finish_login(self: &Arc<Self>, app: WebApp, token: auth::TokenResponse) {
        let mut grant = self.grant(app).lock().await;
        grant.stored.refresh_token = token.refresh_token;
        grant.access = Some((token.access_token, expiry(token.expires_in)));
        self.save(app, &grant.stored);
    }

    pub async fn sign_out(self: &Arc<Self>, app: WebApp) {
        let mut grant = self.grant(app).lock().await;
        grant.stored.refresh_token = None;
        grant.access = None;
        self.save(app, &grant.stored);
    }

    /// A valid access token for `app`, refreshing it when it expires soon.
    async fn token(self: &Arc<Self>, app: WebApp, force_refresh: bool) -> Result<String> {
        let mut grant = self.grant(app).lock().await;
        if !force_refresh {
            if let Some((token, expires)) = &grant.access {
                if *expires > Instant::now() + Duration::from_secs(60) {
                    return Ok(token.clone());
                }
            }
        }
        let refresh_token = grant
            .stored
            .refresh_token
            .clone()
            .ok_or_else(|| anyhow!("app {app:?} não conectado"))?;
        let response = auth::refresh(&grant.stored.client_id, &refresh_token).await?;
        if let Some(rotated) = response.refresh_token {
            grant.stored.refresh_token = Some(rotated);
            self.save(app, &grant.stored);
        }
        grant.access = Some((response.access_token.clone(), expiry(response.expires_in)));
        Ok(response.access_token)
    }

    async fn blocked(self: &Arc<Self>, app: WebApp) -> bool {
        let mut grant = self.grant(app).lock().await;
        match grant.blocked_until {
            Some(until) if Instant::now() < until => true,
            Some(_) => {
                grant.blocked_until = None;
                false
            }
            None => false,
        }
    }

    async fn signed_in(self: &Arc<Self>, app: WebApp) -> bool {
        let grant = self.grant(app).lock().await;
        !grant.stored.client_id.is_empty() && grant.stored.refresh_token.is_some()
    }

    // ------------------------------------------------------ requests --

    /// GET a path (or a full `next` URL) through the apps `route` allows.
    async fn get_json(self: &Arc<Self>, path: &str, route: Route) -> Result<serde_json::Value> {
        let apps: &[WebApp] = match route {
            Route::Personal => &[WebApp::Personal, WebApp::Shared],
            Route::Shared => &[WebApp::Shared],
        };
        if self.is_offline() {
            bail!("sem conexão com a internet");
        }
        let mut last_error = anyhow!("nenhum app da Web API conectado");
        for &app in apps {
            if !self.signed_in(app).await {
                continue;
            }
            if self.blocked(app).await {
                last_error = anyhow!("o Spotify limitou o acesso por um tempo; o app mostra o que tem guardado");
                continue;
            }
            match self.get_with(app, path).await {
                Ok(value) => return Ok(value),
                Err(error) => {
                    log::warn!("{app:?} could not answer {path}: {error:#}");
                    last_error = error;
                }
            }
        }
        Err(last_error)
    }

    async fn get_with(self: &Arc<Self>, app: WebApp, path: &str) -> Result<serde_json::Value> {
        let url = if path.starts_with("https://") {
            path.to_owned()
        } else {
            format!("{API}{path}")
        };
        let mut refreshed = false;
        let mut waited = false;
        loop {
            let token = self.token(app, false).await?;
            let response = self.http.get(&url).bearer_auth(&token).send().await.map_err(net_error)?;
            match response.status().as_u16() {
                200..=299 => return Ok(response.json().await?),
                401 if !refreshed => {
                    refreshed = true;
                    self.token(app, true).await?;
                }
                429 => {
                    let wait = response
                        .headers()
                        .get("retry-after")
                        .and_then(|v| v.to_str().ok())
                        .and_then(|v| v.parse::<u64>().ok())
                        .map(server_duration)
                        .unwrap_or(RATE_LIMIT_WAIT);
                    if wait > RATE_LIMIT_WAIT {
                        // Asking again before then only spends more of the quota.
                        self.grant(app).lock().await.blocked_until = Some(Instant::now() + wait);
                        log::warn!("{app:?} paused by Spotify for {}s", wait.as_secs());
                    }
                    if waited || wait > RATE_LIMIT_WAIT {
                        bail!("o Spotify limitou o acesso por {}", pause_label(wait));
                    }
                    waited = true;
                    tokio::time::sleep(wait).await;
                }
                status => {
                    let detail = response.text().await.unwrap_or_default();
                    log::debug!("HTTP {status} for {url}: {}", detail.chars().take(200).collect::<String>());
                    match status {
                        403 => bail!("o Spotify não liberou isto para o app conectado (403)"),
                        404 => bail!("não encontrado no Spotify (404)"),
                        500..=599 => bail!("o Spotify está com problemas agora ({status})"),
                        _ => bail!("o Spotify recusou o pedido ({status})"),
                    }
                }
            }
        }
    }

    /// Cached GET, stale-while-revalidate: any cached copy answers at once
    /// (unless `refresh`); one older than `ttl` is also fetched again in the
    /// background for next time. Without a copy, the network answers.
    async fn cached<T: DeserializeOwned>(
        self: &Arc<Self>,
        path: &str,
        route: Route,
        ttl: Duration,
        refresh: bool,
    ) -> Result<T> {
        let since = self.changes();
        let file = self.cache_file(path);
        let cached: Option<(u64, serde_json::Value)> = std::fs::read(&file)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok());
        if let Some((saved, value)) = &cached {
            if !refresh && !is_changed(*saved) {
                if now_secs().saturating_sub(*saved) >= ttl.as_secs() {
                    self.revalidate(path.to_owned(), route, file.clone(), since);
                }
                return Ok(serde_json::from_value(value.clone())?);
            }
        }
        match self.get_json(path, route).await {
            Ok(value) => {
                if let Ok(bytes) = serde_json::to_vec(&(now_secs(), &value)) {
                    self.keep(&file, bytes, since);
                }
                Ok(serde_json::from_value(value)?)
            }
            Err(error) => match cached {
                Some((_, value)) => {
                    log::warn!("serving stale {path}: {error:#}");
                    Ok(serde_json::from_value(value)?)
                }
                None => Err(error),
            },
        }
    }

    /// Fetch `path` again in the background and refresh its cached copy;
    /// one fetch per path at a time.
    fn revalidate(self: &Arc<Self>, path: String, route: Route, file: PathBuf, since: u64) {
        if !self.revalidating.lock().unwrap().insert(path.clone()) {
            return;
        }
        let this = Arc::clone(self);
        tokio::spawn(async move {
            match this.get_json(&path, route).await {
                Ok(value) => {
                    if let Ok(bytes) = serde_json::to_vec(&(now_secs(), &value)) {
                        this.keep(&file, bytes, since);
                    }
                }
                Err(error) => log::info!("could not revalidate {path}: {error:#}"),
            }
            this.revalidating.lock().unwrap().remove(&path);
        });
    }

    /// Follow `next` links, appending items, up to [MAX_ITEMS]. Each page is
    /// cached like the first (asking for them on every view spent the daily
    /// quota); a page Spotify does not give now ends the list early instead
    /// of failing all of it.
    async fn all_pages<T: DeserializeOwned>(
        self: &Arc<Self>,
        first: Paging<T>,
        route: Route,
        refresh: bool,
    ) -> Result<(Vec<T>, u32)> {
        let total = first.total;
        let mut items: Vec<T> = first.items.into_iter().flatten().collect();
        let mut next = first.next;
        while let Some(url) = next.take() {
            if items.len() >= MAX_ITEMS {
                break;
            }
            match self.cached::<Paging<T>>(&url, route, PAGE_TTL, refresh).await {
                Ok(page) => {
                    items.extend(page.items.into_iter().flatten());
                    next = page.next;
                }
                Err(error) => {
                    log::warn!("list cut at {} of {total}: {error:#}", items.len());
                    break;
                }
            }
        }
        Ok((items, total))
    }

    fn cache_file(&self, path: &str) -> PathBuf {
        let mut hasher = DefaultHasher::new();
        path.hash(&mut hasher);
        self.dir.join("cache").join(format!("{:016x}.json", hasher.finish()))
    }

    // ------------------------------------------------------- endpoints --

    pub async fn profile(self: &Arc<Self>, refresh: bool) -> Result<Profile> {
        let raw: RawProfile = self
            .cached("/me", Route::Personal, Duration::from_secs(86_400), refresh)
            .await?;
        Ok(Profile {
            display_name: raw.display_name.unwrap_or_else(|| raw.id.clone()),
            id: raw.id,
            image_url: pick_image(&raw.images),
            product: raw.product.unwrap_or_default(),
        })
    }

    pub async fn my_playlists(self: &Arc<Self>, refresh: bool) -> Result<Vec<Playlist>> {
        let first: Paging<RawPlaylist> = self
            .cached("/me/playlists?limit=50", Route::Personal, Duration::from_secs(600), refresh)
            .await?;
        let (items, total) = self.all_pages(first, Route::Personal, refresh).await?;
        let playlists: Vec<Playlist> = items.into_iter().map(RawPlaylist::into_playlist).collect();
        if playlists.len() < total as usize {
            return Err(Cut(playlists).into());
        }
        Ok(dedupe(playlists, |p: &Playlist| &p.id))
    }

    pub async fn playlist_meta(self: &Arc<Self>, id: &str, refresh: bool) -> Result<Playlist> {
        let raw: RawPlaylist = self
            .cached(
                &playlist_meta_path(id),
                Route::Personal,
                Duration::from_secs(600),
                refresh,
            )
            .await?;
        Ok(raw.into_playlist())
    }

    /// Fails with 403 for playlists the user does not own when only a
    /// development-mode app answers; the caller then reads them over the
    /// playback session.
    pub async fn playlist_items(self: &Arc<Self>, id: &str, refresh: bool) -> Result<Vec<Track>> {
        let first: Paging<SavedTrack> = self
            .cached(
                &format!("/playlists/{id}/items?limit=100&market=from_token"),
                Route::Personal,
                Duration::from_secs(600),
                refresh,
            )
            .await?;
        let (items, total) = self.all_pages(first, Route::Personal, refresh).await?;
        let cut = items.len() < total as usize;
        let tracks: Vec<Track> = items.into_iter().filter_map(SavedTrack::into_track).collect();
        if cut {
            return Err(Cut(tracks).into());
        }
        Ok(tracks)
    }

    /// Disk cache for data that does not come from the Web API: a copy
    /// younger than `ttl` and not changed since.
    pub fn load_local<T: DeserializeOwned>(&self, key: &str, ttl: Duration) -> Option<T> {
        let (saved, value): (u64, serde_json::Value) =
            serde_json::from_slice(&std::fs::read(self.cache_file(key)).ok()?).ok()?;
        if is_changed(saved) || now_secs().saturating_sub(saved) >= ttl.as_secs() {
            return None;
        }
        serde_json::from_value(value).ok()
    }

    /// The copy [load_local](Self::load_local) keeps, read up to `max_age`
    /// ago even if changed since: for when Spotify does not answer, where
    /// the list as it was beats none. An edit marks its playlist changed,
    /// and if the read right after failed (a weak network, or offline),
    /// its page and the library had nothing to show until one succeeded.
    pub fn load_saved<T: DeserializeOwned>(&self, key: &str, max_age: Duration) -> Option<T> {
        let (saved, value): (u64, serde_json::Value) =
            serde_json::from_slice(&std::fs::read(self.cache_file(key)).ok()?).ok()?;
        if now_secs().saturating_sub(read_at(saved)) >= max_age.as_secs() {
            return None;
        }
        serde_json::from_value(value).ok()
    }

    pub fn save_local<T: Serialize>(&self, key: &str, value: &T) {
        if let Ok(bytes) = serde_json::to_vec(&(now_secs(), value)) {
            let _ = crate::write_whole(self.cache_file(key), bytes);
        }
    }

    /// [save_local](Self::save_local) for a read that began when
    /// [changes](Self::changes) was `since`: not kept if a change was made
    /// meanwhile, since the read may predate it.
    pub fn save_local_since<T: Serialize>(&self, key: &str, value: &T, since: u64) {
        if let Ok(bytes) = serde_json::to_vec(&(now_secs(), value)) {
            self.keep(&self.cache_file(key), bytes, since);
        }
    }

    /// Where the changes made here stand: taken before a read, so its copy
    /// is kept only if no change came while it ran.
    pub fn changes(&self) -> u64 {
        *self.changes.lock().unwrap()
    }

    /// A copy read when [changes](Self::changes) was `since`, written unless
    /// a change came since: a read that set out before a song was added
    /// could bring the list without it, and kept over the mark it would
    /// stand as fresh for the whole of its ttl.
    fn keep(&self, file: &Path, bytes: Vec<u8>, since: u64) {
        let changes = self.changes.lock().unwrap();
        if *changes == since {
            let _ = crate::write_whole(file, bytes);
        }
    }

    pub async fn liked_tracks(self: &Arc<Self>, offset: u32, limit: u32, refresh: bool) -> Result<TrackPage> {
        let limit = limit.clamp(1, 50);
        let page: Paging<SavedTrack> = self
            .cached(
                &format!("/me/tracks?limit={limit}&offset={offset}&market=from_token"),
                Route::Personal,
                Duration::from_secs(300),
                refresh,
            )
            .await?;
        let next_offset = page.next.as_ref().map(|_| offset + limit);
        Ok(TrackPage {
            total: page.total,
            next_offset,
            tracks: page
                .items
                .into_iter()
                .flatten()
                .filter_map(SavedTrack::into_track)
                .collect(),
        })
    }

    pub async fn saved_albums(self: &Arc<Self>, refresh: bool) -> Result<Vec<Album>> {
        let first: Paging<SavedAlbum> = self
            .cached("/me/albums?limit=50", Route::Personal, Duration::from_secs(600), refresh)
            .await?;
        let (items, _) = self.all_pages(first, Route::Personal, refresh).await?;
        let albums = items.iter().filter_map(|saved| saved.album.to_album()).collect();
        Ok(dedupe(albums, |a: &Album| &a.id))
    }

    pub async fn album(self: &Arc<Self>, id: &str, refresh: bool) -> Result<AlbumDetail> {
        let mut raw: RawAlbum = self
            .cached(
                &format!("/albums/{id}?market=from_token"),
                Route::Personal,
                Duration::from_secs(86_400),
                refresh,
            )
            .await?;
        let album = raw.to_album().ok_or_else(|| anyhow!("álbum sem id"))?;
        let tracks = match raw.tracks.take() {
            Some(first) => self.all_pages(first, Route::Personal, refresh).await?.0,
            None => Vec::new(),
        };
        Ok(AlbumDetail {
            tracks: tracks
                .into_iter()
                .filter_map(|track| track.into_track(Some(&raw)))
                .collect(),
            album,
        })
    }

    pub async fn saved_shows(self: &Arc<Self>, refresh: bool) -> Result<Vec<Show>> {
        let first: Paging<SavedShow> = self
            .cached("/me/shows?limit=50", Route::Personal, Duration::from_secs(600), refresh)
            .await?;
        let (items, _) = self.all_pages(first, Route::Personal, refresh).await?;
        let shows = items.into_iter().map(|saved| saved.show.into_show()).collect();
        Ok(dedupe(shows, |s: &Show| &s.id))
    }

    /// The show and its latest 50 episodes. Episodes are kept only briefly:
    /// their resume points move as the user listens.
    pub async fn show(self: &Arc<Self>, id: &str, refresh: bool) -> Result<ShowDetail> {
        let show_path = format!("/shows/{id}?market=from_token");
        let episodes_path = format!("/shows/{id}/episodes?limit=50&market=from_token");
        let (raw, page) = tokio::join!(
            self.cached::<RawShow>(&show_path, Route::Personal, Duration::from_secs(86_400), refresh),
            self.cached::<Paging<RawEpisode>>(&episodes_path, Route::Personal, Duration::from_secs(300), refresh),
        );
        let show = raw?.into_show();
        let episodes = page?
            .items
            .into_iter()
            .flatten()
            .map(|episode| episode.into_episode(show.image_url.as_deref()))
            .collect();
        Ok(ShowDetail {
            episodes: dedupe(episodes, |e: &Episode| &e.id),
            show,
        })
    }

    pub async fn artist(self: &Arc<Self>, id: &str, refresh: bool) -> Result<ArtistDetail> {
        let ttl = Duration::from_secs(86_400);
        let raw: RawArtist = self
            .cached(&format!("/artists/{id}"), Route::Personal, ttl, refresh)
            .await?;
        let top: TopTracks = self
            .cached(
                &format!("/artists/{id}/top-tracks?market=from_token"),
                Route::Personal,
                ttl,
                refresh,
            )
            .await?;
        let albums: Paging<RawAlbum> = self
            .cached(
                &format!("/artists/{id}/albums?include_groups=album,single&limit=10&market=from_token"),
                Route::Personal,
                ttl,
                refresh,
            )
            .await?;
        Ok(ArtistDetail {
            artist: raw.into_artist(),
            top_tracks: top.tracks.into_iter().filter_map(|t| t.into_track(None)).collect(),
            albums: dedupe(
                albums.items.iter().flatten().filter_map(RawAlbum::to_album).collect(),
                |a: &Album| &a.id,
            ),
        })
    }

    /// Plays on any device of the account after `after_ms` (Unix ms), newest
    /// first, at most 50: Spotify keeps no more. Asked fresh each time.
    pub async fn plays_after(self: &Arc<Self>, after_ms: u64) -> Result<Vec<RecentPlay>> {
        let path = format!("/me/player/recently-played?limit=50&after={after_ms}");
        // Straight from the API: each cursor is a new path, not worth a cache file.
        let page: Paging<RawRecentPlay> = serde_json::from_value(self.get_json(&path, Route::Personal).await?)?;
        Ok(page
            .items
            .into_iter()
            .flatten()
            .filter_map(|play| {
                Some(RecentPlay {
                    track: play.track?.into_track(None)?,
                    context_uri: play.context.and_then(|c| c.uri),
                    played_at: play.played_at?,
                })
            })
            .collect())
    }

    /// The last 50 plays, newest first, with the playlist or album each
    /// came from. Spotify gives no per-playlist play counts; these contexts
    /// are the closest signal of what is listened to most.
    pub async fn recently_played(self: &Arc<Self>, refresh: bool) -> Result<Vec<RecentPlay>> {
        let page: Paging<RawRecentPlay> = self
            .cached("/me/player/recently-played?limit=50", Route::Personal, Duration::from_secs(300), refresh)
            .await?;
        Ok(page
            .items
            .into_iter()
            .flatten()
            .filter_map(|play| {
                Some(RecentPlay {
                    track: play.track?.into_track(None)?,
                    context_uri: play.context.and_then(|c| c.uri),
                    played_at: play.played_at.unwrap_or_default(),
                })
            })
            .collect())
    }

    /// The user's most played tracks of the last weeks.
    pub async fn top_tracks(self: &Arc<Self>, refresh: bool) -> Result<Vec<Track>> {
        let page: Paging<RawTrack> = self
            .cached("/me/top/tracks?time_range=short_term&limit=30", Route::Personal, Duration::from_secs(3600), refresh)
            .await?;
        Ok(page.items.into_iter().flatten().filter_map(|t| t.into_track(None)).collect())
    }

    /// The user's most played artists of the last months.
    pub async fn top_artists(self: &Arc<Self>, refresh: bool) -> Result<Vec<Artist>> {
        let page: Paging<RawArtist> = self
            .cached("/me/top/artists?time_range=medium_term&limit=20", Route::Personal, Duration::from_secs(3600), refresh)
            .await?;
        Ok(dedupe(
            page.items.into_iter().flatten().map(RawArtist::into_artist).collect(),
            |a: &Artist| &a.id,
        ))
    }

    /// Songs, albums and artists from the personal app (10 each, its
    /// limit); playlists only from the shared app.
    pub async fn search(self: &Arc<Self>, query: &str) -> Result<SearchResults> {
        let q = urlencoding::encode(query.trim());
        let catalogue_path = format!("/search?q={q}&type=track,album,artist&limit=10&market=from_token");
        let playlists_path = format!("/search?q={q}&type=playlist&limit=20");
        let catalogue = self.get_json(&catalogue_path, Route::Personal);
        let playlists = async {
            if self.signed_in(WebApp::Shared).await {
                self.get_json(&playlists_path, Route::Shared).await
            } else {
                Ok(serde_json::Value::Null)
            }
        };
        let (catalogue, playlists) = tokio::join!(catalogue, playlists);
        let catalogue: RawSearch = serde_json::from_value(catalogue?)?;
        let playlists: RawSearch = playlists
            .ok()
            .and_then(|value| serde_json::from_value(value).ok())
            .unwrap_or_default();

        Ok(SearchResults {
            tracks: catalogue
                .tracks
                .map(|p| p.items.into_iter().flatten().filter_map(|t| t.into_track(None)).collect())
                .unwrap_or_default(),
            albums: dedupe(
                catalogue
                    .albums
                    .map(|p| p.items.iter().flatten().filter_map(RawAlbum::to_album).collect())
                    .unwrap_or_default(),
                |a: &Album| &a.id,
            ),
            artists: dedupe(
                catalogue
                    .artists
                    .map(|p| p.items.into_iter().flatten().map(RawArtist::into_artist).collect())
                    .unwrap_or_default(),
                |a: &Artist| &a.id,
            ),
            playlists: dedupe(
                playlists
                    .playlists
                    .map(|p| p.items.into_iter().flatten().map(RawPlaylist::into_playlist).collect())
                    .unwrap_or_default(),
                |p: &Playlist| &p.id,
            ),
        })
    }
}

fn expiry(expires_in: u64) -> Instant {
    Instant::now() + server_duration(expires_in)
}

/// Seconds a server gave (a token's life, a pause asked for), at most a
/// day: a clock moved past what it can hold panics, and over the core's
/// boundary a panic is a crash.
fn server_duration(seconds: u64) -> Duration {
    Duration::from_secs(seconds.min(86_400))
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default()
}

/// Also the cache key [`WebApi::forget_playlist`] drops.
fn playlist_meta_path(id: &str) -> String {
    format!("/playlists/{id}?fields=id,uri,name,description,images,owner(id,display_name),tracks(total),items(total),followers(total)")
}

// ------------------------------------------------------------- writes --

/// Most URIs one library request takes.
const LIBRARY_CHUNK: usize = 40;
/// Most URIs one playlist request takes.
const PLAYLIST_CHUNK: usize = 100;

fn encode_uris(uris: &[String]) -> String {
    uris.iter().map(|uri| uri.replace(':', "%3A")).collect::<Vec<_>>().join(",")
}

impl WebApi {
    /// A change to the user's account, with the personal app and then the
    /// shared one. Answers the JSON body, or Null when there is none.
    async fn write(
        self: &Arc<Self>,
        method: reqwest::Method,
        path: &str,
        body: Option<serde_json::Value>,
    ) -> Result<serde_json::Value> {
        let url = format!("{API}{path}");
        let mut last_error = anyhow!("nenhum app da Web API conectado");
        for app in [WebApp::Personal, WebApp::Shared] {
            if !self.signed_in(app).await || self.blocked(app).await {
                continue;
            }
            let mut refreshed = false;
            let result: Result<serde_json::Value> = loop {
                let token = self.token(app, refreshed).await?;
                let mut request = self.http.request(method.clone(), &url).bearer_auth(&token);
                request = match &body {
                    Some(body) => request.json(body),
                    // Spotify answers 411 to a bodiless write without it.
                    None => request.header(reqwest::header::CONTENT_LENGTH, 0),
                };
                let response = request.send().await.map_err(net_error)?;
                let status = response.status().as_u16();
                if status == 401 && !refreshed {
                    refreshed = true;
                    continue;
                }
                let text = response.text().await.unwrap_or_default();
                break match status {
                    200..=299 => Ok(serde_json::from_str(&text).unwrap_or(serde_json::Value::Null)),
                    403 => Err(anyhow!("o Spotify não deixou mudar isto (403)")),
                    404 => Err(anyhow!("não encontrado no Spotify (404)")),
                    429 => Err(anyhow!("muitas mudanças seguidas, tente em instantes")),
                    _ => Err(anyhow!("o Spotify recusou a mudança ({status})")),
                }
                .map_err(|error| {
                    log::warn!("{app:?} {method} {path}: {status} {}", text.chars().take(200).collect::<String>());
                    error
                });
            };
            match result {
                Ok(value) => return Ok(value),
                Err(error) => last_error = error,
            }
        }
        Err(last_error)
    }

    /// Marks the cached copy of a read as changed: the next read asks
    /// Spotify first, and still has the copy if Spotify does not answer.
    /// The pages after a list's first, cached under the `next` links the
    /// copies carry, are marked too: a song added to a long playlist lands
    /// on its last page, which [all_pages](Self::all_pages) otherwise kept
    /// serving from before the change.
    pub(crate) fn forget(&self, path: &str) {
        let mut changes = self.changes.lock().unwrap();
        *changes += 1;
        let mut path = path.to_owned();
        // Bounded, in case Spotify ever sends `next` links that loop.
        for _ in 0..=MAX_ITEMS {
            let file = self.cache_file(&path);
            let Some((saved, value)) = std::fs::read(&file).ok().and_then(|bytes| serde_json::from_slice::<(u64, serde_json::Value)>(&bytes).ok()) else {
                return;
            };
            let next = value.get("next").and_then(|next| next.as_str()).map(str::to_owned);
            if let Ok(bytes) = serde_json::to_vec(&(saved | CHANGED, value)) {
                let _ = crate::write_whole(&file, bytes);
            }
            match next {
                Some(next) => path = next,
                None => return,
            }
        }
    }

    pub(crate) fn forget_library(&self) {
        self.forget("/me/playlists?limit=50");
        self.forget("/me/albums?limit=50");
        self.forget("/me/shows?limit=50");
        self.forget("/me/tracks?limit=50&offset=0&market=from_token");
    }

    pub(crate) fn forget_playlist(&self, id: &str) {
        self.forget(&format!("/playlists/{id}/items?limit=100&market=from_token"));
        self.forget(&playlist_meta_path(id));
        self.forget("/me/playlists?limit=50");
    }

    /// Saves songs, albums, playlists or shows (any Spotify URI) to the library.
    pub async fn set_saved(self: &Arc<Self>, uris: &[String], on: bool) -> Result<()> {
        let method = if on { reqwest::Method::PUT } else { reqwest::Method::DELETE };
        for chunk in uris.chunks(LIBRARY_CHUNK) {
            self.write(method.clone(), &format!("/me/library?uris={}", encode_uris(chunk)), None).await?;
        }
        self.forget_library();
        Ok(())
    }

    /// Whether each URI is in the library, in order.
    pub async fn saved(self: &Arc<Self>, uris: &[String]) -> Result<Vec<bool>> {
        let mut found = Vec::with_capacity(uris.len());
        for chunk in uris.chunks(LIBRARY_CHUNK) {
            let value = self.get_json(&format!("/me/library/contains?uris={}", encode_uris(chunk)), Route::Personal).await?;
            let flags: Vec<bool> = serde_json::from_value(value)?;
            found.extend(flags);
        }
        Ok(found)
    }

    pub async fn create_playlist(self: &Arc<Self>, name: &str, description: &str) -> Result<Playlist> {
        let body = serde_json::json!({ "name": name, "description": description, "public": false });
        let value = self.write(reqwest::Method::POST, "/me/playlists", Some(body)).await?;
        self.forget("/me/playlists?limit=50");
        let raw: RawPlaylist = serde_json::from_value(value)?;
        Ok(raw.into_playlist())
    }

    /// At the end, or from `position` on (undoing a removal puts a song back).
    pub async fn add_to_playlist(self: &Arc<Self>, id: &str, uris: &[String], position: Option<u32>) -> Result<()> {
        for (i, chunk) in uris.chunks(PLAYLIST_CHUNK).enumerate() {
            let mut body = serde_json::json!({ "uris": chunk });
            if let Some(at) = position {
                body["position"] = (at as usize + i * PLAYLIST_CHUNK).into();
            }
            self.write(reqwest::Method::POST, &format!("/playlists/{id}/items"), Some(body)).await?;
        }
        self.forget_playlist(id);
        Ok(())
    }

    /// Removes every occurrence of these songs from the playlist.
    pub async fn remove_from_playlist(self: &Arc<Self>, id: &str, uris: &[String]) -> Result<()> {
        for chunk in uris.chunks(PLAYLIST_CHUNK) {
            let items: Vec<serde_json::Value> = chunk.iter().map(|uri| serde_json::json!({ "uri": uri })).collect();
            let body = serde_json::json!({ "items": items });
            self.write(reqwest::Method::DELETE, &format!("/playlists/{id}/items"), Some(body)).await?;
        }
        self.forget_playlist(id);
        Ok(())
    }

    pub async fn edit_playlist(self: &Arc<Self>, id: &str, name: &str, description: &str) -> Result<()> {
        let body = serde_json::json!({ "name": name, "description": description });
        self.write(reqwest::Method::PUT, &format!("/playlists/{id}"), Some(body)).await?;
        self.forget_playlist(id);
        Ok(())
    }
}


impl WebApi {
    /// The cached copy of a read, however old, without asking Spotify.
    fn peek<T: DeserializeOwned>(&self, path: &str) -> Option<T> {
        let (_, value): (u64, serde_json::Value) =
            serde_json::from_slice(&std::fs::read(self.cache_file(path)).ok()?).ok()?;
        serde_json::from_value(value).ok()
    }

    /// A playlist's details as last read from the Web API, if ever (for
    /// what only it knows, like how many people saved it).
    pub fn cached_playlist_meta(&self, id: &str) -> Option<Playlist> {
        self.peek::<RawPlaylist>(&playlist_meta_path(id)).map(RawPlaylist::into_playlist)
    }

    /// Where the user stopped in each episode, as the Web API last said
    /// (the session's metadata does not carry it).
    pub fn cached_show_progress(&self, id: &str) -> std::collections::HashMap<String, (u32, bool)> {
        self.peek::<Paging<RawEpisode>>(&format!("/shows/{id}/episodes?limit=50&market=from_token"))
            .map(|page| {
                page.items
                    .into_iter()
                    .flatten()
                    .map(|raw| raw.into_episode(None))
                    .map(|e| (e.uri, (e.resume_position_ms, e.fully_played)))
                    .collect()
            })
            .unwrap_or_default()
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_huge_duration_from_the_server_does_not_panic() {
        assert!(expiry(u64::MAX) > Instant::now());
        assert_eq!(server_duration(u64::MAX), Duration::from_secs(86_400));
    }

    #[test]
    fn playlist_items_accept_old_and_new_field_names() {
        let new: Paging<SavedTrack> = serde_json::from_str(
            r#"{"items":[{"item":{"id":"a","uri":"spotify:track:a","name":"A","type":"track"}}],"total":1,"next":null}"#,
        )
        .unwrap();
        let old: Paging<SavedTrack> = serde_json::from_str(
            r#"{"items":[{"track":{"id":"b","uri":"spotify:track:b","name":"B","type":"track"}},null],"total":2,"next":null}"#,
        )
        .unwrap();
        let titles = |page: Paging<SavedTrack>| -> Vec<String> {
            page.items
                .into_iter()
                .flatten()
                .filter_map(|s| s.item?.into_track(None))
                .map(|t| t.title)
                .collect()
        };
        assert_eq!(titles(new), ["A"]);
        assert_eq!(titles(old), ["B"]);
    }

    #[test]
    fn episodes_and_local_files_are_skipped() {
        let page: Paging<SavedTrack> = serde_json::from_str(
            r#"{"items":[
                {"item":{"id":"e","uri":"spotify:episode:e","name":"E","type":"episode"}},
                {"item":{"id":null,"uri":"spotify:local:x","name":"L","is_local":true}}
            ],"total":2,"next":null}"#,
        )
        .unwrap();
        assert!(page.items.into_iter().flatten().all(|s| s.item.unwrap().into_track(None).is_none()));
    }

    #[test]
    fn episodes_without_art_publisher_or_resume_point() {
        let page: Paging<RawEpisode> = serde_json::from_str(
            r#"{"items":[
                {"id":"a","uri":"spotify:episode:a","name":"A","description":"One  two\nthree","images":null,
                 "duration_ms":60000,"release_date":"2026-03-14","resume_point":{"fully_played":true,"resume_position_ms":0}},
                {"id":"b","uri":"spotify:episode:b","name":"B","is_externally_hosted":true},
                null
            ],"total":2,"next":null}"#,
        )
        .unwrap();
        let episodes: Vec<Episode> = page.items.into_iter().flatten().map(|e| e.into_episode(Some("show.jpg"))).collect();
        assert_eq!(episodes[0].description, "One two three");
        assert_eq!(episodes[0].image_url.as_deref(), Some("show.jpg"));
        assert!(episodes[0].fully_played && episodes[0].playable);
        assert!(!episodes[1].playable && episodes[1].resume_position_ms == 0);
        let show: RawShow = serde_json::from_str(r#"{"id":"s","uri":"spotify:show:s","name":"S","images":[]}"#).unwrap();
        assert_eq!(show.into_show().publisher, "");
    }

    #[test]
    fn short_text_cuts_at_a_word() {
        assert_eq!(short_text("one two three", 9), "one two…");
        assert_eq!(short_text("short", 9), "short");
    }

    #[test]
    fn dedupe_keeps_first_of_each_id() {
        let items = vec![("a", 1), ("b", 2), ("a", 3)];
        assert_eq!(dedupe(items, |item| item.0), vec![("a", 1), ("b", 2)]);
    }

    #[test]
    fn picks_a_medium_image() {
        let images = [
            RawImage { url: "640".into(), width: Some(640) },
            RawImage { url: "300".into(), width: Some(300) },
            RawImage { url: "64".into(), width: Some(64) },
        ];
        assert_eq!(pick_image(&images).as_deref(), Some("300"));
        assert_eq!(pick_image(&images[2..]).as_deref(), Some("64"));
    }

    /// A cache in its own directory, removed when dropped.
    struct Scratch(PathBuf, WebApi);

    impl Scratch {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("nexfy-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            let web = WebApi::new(&dir);
            Scratch(dir, web)
        }

        fn put(&self, path: &str, value: serde_json::Value) {
            std::fs::write(self.1.cache_file(path), serde_json::to_vec(&(now_secs(), value)).unwrap()).unwrap();
        }

        fn stamp(&self, path: &str) -> u64 {
            let (saved, _): (u64, serde_json::Value) =
                serde_json::from_slice(&std::fs::read(self.1.cache_file(path)).unwrap()).unwrap();
            saved
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn forgetting_a_list_marks_its_later_pages() {
        let cache = Scratch::new("forget-pages");
        let first = "/playlists/x/items?limit=100&market=from_token";
        let second = "https://api.spotify.com/v1/playlists/x/items?offset=100&limit=100";
        let third = "https://api.spotify.com/v1/playlists/x/items?offset=200&limit=100";
        cache.put(first, serde_json::json!({ "items": [], "total": 250, "next": second }));
        cache.put(second, serde_json::json!({ "items": [], "total": 250, "next": third }));
        cache.put(third, serde_json::json!({ "items": [], "total": 250, "next": null }));
        let other = "/playlists/y/items?limit=100&market=from_token";
        cache.put(other, serde_json::json!({ "items": [], "total": 0, "next": null }));

        cache.1.forget(first);

        for page in [first, second, third] {
            assert!(is_changed(cache.stamp(page)), "{page}");
        }
        assert!(!is_changed(cache.stamp(other)));
    }

    #[test]
    fn a_changed_copy_still_answers_when_spotify_does_not() {
        let cache = Scratch::new("forget-fallback");
        let web = &cache.1;
        web.save_local("session:playlist5:x", &vec!["a"]);
        web.forget("session:playlist5:x");
        let fresh = Duration::from_secs(20 * 60);
        let month = Duration::from_secs(30 * 86_400);
        assert_eq!(web.load_local::<Vec<String>>("session:playlist5:x", fresh), None);
        assert_eq!(web.load_local::<Vec<String>>("session:playlist5:x", month), None);
        assert_eq!(web.load_saved::<Vec<String>>("session:playlist5:x", month), Some(vec!["a".to_owned()]));
        // How it was marked before: no time left to judge it by.
        std::fs::write(web.cache_file("session:playlist5:y"), b"[0,[\"b\"]]").unwrap();
        assert_eq!(web.load_saved::<Vec<String>>("session:playlist5:y", month), None);
    }

    #[test]
    fn a_read_begun_before_a_change_is_not_kept() {
        let cache = Scratch::new("forget-race");
        let web = &cache.1;
        let since = web.changes();
        web.forget("session:rootlist");
        web.save_local_since("session:rootlist", &vec!["before"], since);
        assert_eq!(web.load_local::<Vec<String>>("session:rootlist", Duration::from_secs(600)), None);
        web.save_local_since("session:rootlist", &vec!["after"], web.changes());
        assert_eq!(
            web.load_local::<Vec<String>>("session:rootlist", Duration::from_secs(600)),
            Some(vec!["after".to_owned()])
        );
    }
}

/// A track object from any endpoint (e.g. the player's `item`).
pub fn parse_track(value: serde_json::Value) -> Option<Track> {
    serde_json::from_value::<RawTrack>(value).ok()?.into_track(None)
}

impl WebApi {
    /// Access tokens for the player endpoints, personal app first.
    pub async fn player_tokens(self: &Arc<Self>) -> Vec<String> {
        let mut tokens = Vec::new();
        for app in [WebApp::Personal, WebApp::Shared] {
            if self.signed_in(app).await && !self.blocked(app).await {
                match self.token(app, false).await {
                    Ok(token) => tokens.push(token),
                    Err(error) => log::info!("{app:?} has no player token: {error:#}"),
                }
            }
        }
        tokens
    }
}
