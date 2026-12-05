use std::collections::HashMap;
use std::path::PathBuf;

use async_trait::async_trait;
use config::{MusicService, Source};
use db::Db;
use futures_util::StreamExt;

use crate::{
    nextcloud::{ArtTrack, NextcloudAlbum, NextcloudClient, NextcloudTrack},
    server_ops::ServerConn,
};

use super::{
    AlbumType, ArtistView, AuthOutcome, Capabilities, FavoritesSync, LibrarySnapshot, MediaSource,
    PlaylistOps, RadioSeeds, SourceError, StreamInfo,
};

/// Item ids are remote paths: oc:fileid survives renames but needs a lookup to
/// address, and every URL here is built from the path anyway.
pub(super) struct NextcloudSource {
    db: Db,
    source: Source,
    client: Option<NextcloudClient>,
    folders: Vec<String>,
}

impl NextcloudSource {
    pub(super) fn new(db: Db, source: Source, conn: &ServerConn) -> Self {
        // A bad URL reports Connectivity from the ops, rather than failing here.
        let client = NextcloudClient::new(&conn.url, &conn.user_id, &conn.token)
            .inspect_err(|e| tracing::warn!(error = %e, "nextcloud client unavailable"))
            .ok();
        Self {
            db,
            source,
            client,
            folders: conn.folders.clone(),
        }
    }

    fn client(&self) -> Result<&NextcloudClient, SourceError> {
        self.client.as_ref().ok_or(SourceError::Connectivity)
    }

    /// Album art already stored, by album id. Both passes carry it forward so a
    /// sync that stops early cannot drop a cached or a manual cover.
    async fn stored_art(&self) -> HashMap<String, reader::Album> {
        self.db
            .albums(&self.source)
            .await
            .unwrap_or_else(|e| {
                tracing::warn!(error = %e, "could not reuse stored nextcloud album art");
                Vec::new()
            })
            .into_iter()
            .map(|album| (album.id.clone(), album))
            .collect()
    }
}

/// The cover to keep for an album whose art pass just produced `fetched`. A
/// manual cover always wins, matching the sync's own merge.
fn keep_cover(held: Option<&reader::Album>, fetched: Option<&str>) -> (Option<PathBuf>, bool) {
    let manual = held.is_some_and(|album| album.manual_cover);
    let held_path = held.and_then(|album| album.cover_path.clone());
    if manual || fetched.is_none() {
        return (held_path, manual);
    }
    (fetched.map(PathBuf::from), false)
}

const CAPABILITIES: Capabilities = Capabilities {
    edit_tags: false,
    delete_from_disk: false,
    scan_folders: false,
    folders: false,
    sync: true,
    downloads: true,
    discover: false,
    radio: RadioSeeds::NONE,
    playlists: PlaylistOps::None, // none over raw WebDAV, the Music app's are Subsonic
    artist_view: ArtistView::Library,
    albums: AlbumType::Standard,
    favorites_sync: FavoritesSync::Instant,
};

/// Art fetches in flight at once, enough to hide the round trips without
/// loading someone's home instance like a scan.
const ART_CONCURRENCY: usize = 8;

/// Duration probes in flight at once, held back like the art fetches.
const DURATION_CONCURRENCY: usize = 8;

/// Track rows per write while a pass is still running.
const TRACK_WRITE_BATCH: usize = 25;

/// Cache one album's art: a sidecar image if there is one, else the picture the
/// tracks carry. Parts come by value because a future borrowing the album fails
/// lifetime inference once buffered inside an `async_trait` method.
async fn album_art(
    client: &NextcloudClient,
    sidecar: Option<String>,
    art_track: Option<ArtTrack>,
) -> Option<String> {
    let cached = match &sidecar {
        Some(remote) => client.cache_cover(remote).await,
        None => None,
    };
    match (cached, &art_track) {
        (None, Some(track)) => client.cache_track_art(track).await,
        (cached, _) => cached,
    }
    .map(|path| path.to_string_lossy().into_owned())
}

/// Track lengths already stored, by remote path. A header stating no length
/// leaves no mark to reuse, so such a track is probed again every scan.
async fn stored_durations(db: &Db, source: &Source, paths: &[String]) -> HashMap<String, u64> {
    db.tracks_by_keys(source, paths)
        .await
        .unwrap_or_else(|e| {
            tracing::warn!(error = %e, "could not reuse stored nextcloud durations");
            Vec::new()
        })
        .into_iter()
        .filter(|track| track.duration > 0)
        .map(|track| (track.id.key().into_owned(), track.duration))
        .collect()
}

/// Cached art, or the sentinel that stops the resolver guessing at a URL.
fn cover_ref(cached: Option<&str>) -> &str {
    cached.unwrap_or(reader::CoverRef::NO_COVER)
}

/// One library row from a scanned album.
fn album_row(
    album: NextcloudAlbum,
    cover_path: Option<PathBuf>,
    manual_cover: bool,
) -> reader::Album {
    reader::Album {
        // No cover segment: a remote path can hold the ':' the ref splits on.
        id: reader::CoverRef::stored_item_ref(MusicService::Nextcloud, &album.path, None),
        title: album.title,
        artist: album.artist,
        genre: String::new(),
        year: 0,
        cover_path,
        manual_cover,
    }
}

/// One library row from a scanned track. The index pass has neither a duration
/// nor cached art yet and passes 0 and `None`; the full pass fills both.
fn track_row(track: NextcloudTrack, duration: u64, cover: Option<&str>) -> reader::Track {
    reader::Track {
        id: reader::models::TrackId::Server {
            service: MusicService::Nextcloud,
            item_id: track.path,
        },
        cover: Some(cover_ref(cover).to_string()),
        album_id: reader::CoverRef::stored_item_ref(
            MusicService::Nextcloud,
            &track.album_path,
            None,
        ),
        title: track.title,
        artist: track.artist.clone(),
        album: track.album,
        duration,
        khz: 0,
        bitrate: 0,
        track_number: track.track_number,
        disc_number: track.disc_number,
        musicbrainz_release_id: None,
        musicbrainz_recording_id: None,
        musicbrainz_track_id: None,
        playlist_item_id: None,
        artists: vec![track.artist],
    }
}

#[async_trait]
impl MediaSource for NextcloudSource {
    fn source(&self) -> &Source {
        &self.source
    }
    fn db(&self) -> &Db {
        &self.db
    }

    fn capabilities(&self) -> Capabilities {
        CAPABILITIES
    }

    /// The tree alone, which is one PROPFIND per root. Durations and art are
    /// what make the full pass slow, so this lands a browsable library in about
    /// a second and leaves those to follow. Albums are left to the full pass:
    /// writing them here with no cover would drop a manual one if the sync were
    /// interrupted before the art was cached.
    async fn fetch_library_index(&self) -> Result<Option<LibrarySnapshot>, SourceError> {
        let (albums, tracks) = self
            .client()?
            .scan(&self.folders)
            .await
            .map_err(SourceError::Backend)?;

        let held = self.stored_art().await;
        let albums = albums
            .into_iter()
            .map(|album| {
                let id =
                    reader::CoverRef::stored_item_ref(MusicService::Nextcloud, &album.path, None);
                let (cover, manual) = keep_cover(held.get(&id), None);
                album_row(album, cover, manual)
            })
            .collect();

        // Carry existing rows' durations and art forward: this pass runs at
        // every sync start, and writing zeros here wiped what the previous
        // run's probes had already landed.
        let paths: Vec<String> = tracks.iter().map(|track| track.path.clone()).collect();
        let existing: HashMap<String, reader::Track> = self
            .db
            .tracks_by_keys(&self.source, &paths)
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|track| (track.id.key().into_owned(), track))
            .collect();

        Ok(Some(LibrarySnapshot {
            albums,
            tracks: tracks
                .into_iter()
                .map(|track| {
                    let held = existing.get(&track.path);
                    let duration = held.map_or(0, |row| row.duration);
                    let cover = held
                        .and_then(|row| row.cover.as_deref())
                        .filter(|cover| *cover != reader::CoverRef::NO_COVER);
                    track_row(track, duration, cover)
                })
                .collect(),
            artist_images: Vec::new(),
        }))
    }

    async fn fetch_library(&self) -> Result<LibrarySnapshot, SourceError> {
        let client = self.client()?;
        let (albums, tracks) = client
            .scan(&self.folders)
            .await
            .map_err(SourceError::Backend)?;

        let mut jobs = Vec::with_capacity(albums.len());
        for album in &albums {
            jobs.push(album_art(
                client,
                album.cover_path.clone(),
                album.art_track.clone(),
            ));
        }

        let held = self.stored_art().await;
        // Each album is written as its art arrives, in scan order, so the grid
        // fills in and a sync that stops early keeps what it already fetched.
        let mut art = futures_util::stream::iter(jobs).buffered(ART_CONCURRENCY);
        let mut scanned = albums.into_iter();
        // Per album, before the tracks, so an album's tracks share one file.
        let mut cached_covers: HashMap<String, String> = HashMap::new();
        let mut out_albums = Vec::new();

        while let Some(fetched) = art.next().await {
            let Some(album) = scanned.next() else { break };
            if let Some(path) = &fetched {
                cached_covers.insert(album.path.clone(), path.clone());
            }
            let id = reader::CoverRef::stored_item_ref(MusicService::Nextcloud, &album.path, None);
            let (cover, manual) = keep_cover(held.get(&id), fetched.as_deref());
            let row = album_row(album, cover, manual);
            self.upsert_albums(std::slice::from_ref(&row)).await?;
            out_albums.push(row);
        }

        let paths: Vec<String> = tracks.iter().map(|track| track.path.clone()).collect();
        let stored = stored_durations(&self.db, &self.source, &paths).await;

        // Rows go in with their art before the length probes, so the covers are
        // there even if the sync stops in the pass that takes the longest.
        let mut out_tracks: Vec<reader::Track> = tracks
            .into_iter()
            .map(|track| {
                let cached = cached_covers.get(&track.album_path).map(String::as_str);
                // 0 when neither the listing nor a stored header stated one.
                let duration = stored.get(&track.path).copied().unwrap_or(0);
                track_row(track, duration, cached)
            })
            .collect();
        for chunk in out_tracks.chunks(TRACK_WRITE_BATCH) {
            self.upsert_tracks(chunk).await?;
        }

        // Owned, for the same lifetime reason album_art takes owned parts.
        let missing: Vec<String> = paths
            .iter()
            .filter(|path| !stored.contains_key(*path))
            .cloned()
            .collect();
        let at: HashMap<&str, usize> = paths
            .iter()
            .enumerate()
            .map(|(i, path)| (path.as_str(), i))
            .collect();

        let mut probes = futures_util::stream::iter(missing.into_iter().map(|path| async move {
            let secs = client.probe_duration(&path).await?;
            Some((path, secs))
        }))
        .buffered(DURATION_CONCURRENCY);

        // Flushed in batches so lengths appear as they resolve rather than all
        // at the end, which is where an interrupted sync used to lose them.
        let mut pending: Vec<usize> = Vec::new();
        while let Some(probed) = probes.next().await {
            let Some((path, secs)) = probed else { continue };
            let Some(&i) = at.get(path.as_str()) else {
                continue;
            };
            out_tracks[i].duration = secs;
            pending.push(i);
            if pending.len() >= TRACK_WRITE_BATCH {
                let rows: Vec<reader::Track> =
                    pending.drain(..).map(|i| out_tracks[i].clone()).collect();
                self.upsert_tracks(&rows).await?;
            }
        }
        if !pending.is_empty() {
            let rows: Vec<reader::Track> =
                pending.drain(..).map(|i| out_tracks[i].clone()).collect();
            self.upsert_tracks(&rows).await?;
        }

        Ok(LibrarySnapshot {
            albums: out_albums,
            tracks: out_tracks,
            artist_images: Vec::new(),
        })
    }

    async fn resolve_stream(&self, item_id: &str) -> Result<StreamInfo, SourceError> {
        Ok(StreamInfo {
            url: self.client()?.stream_url(item_id),
            format: None,
            user_agent: None,
            // The scan probed the header; repeating it costs a round trip per play.
            duration_secs: None,
            bitrate: None,
            content_length: None,
        })
    }

    async fn validate(&self) -> AuthOutcome {
        let Ok(client) = self.client() else {
            return AuthOutcome::Unreachable;
        };
        match client.ping().await {
            Ok(()) => AuthOutcome::Valid,
            Err(e) if e.is_auth_error() => AuthOutcome::Expired,
            Err(_) => AuthOutcome::Unreachable,
        }
    }

    async fn fetch_favorites(&self) -> Result<Vec<String>, SourceError> {
        self.client()?
            .favorites(&self.folders)
            .await
            .map_err(SourceError::Backend)
    }

    async fn push_favorite(&self, item_id: &str, on: bool) -> Result<(), SourceError> {
        self.client()?
            .set_favorite(item_id, on)
            .await
            .map_err(SourceError::Backend)
    }

    async fn add_to_playlist(
        &self,
        _playlist_id: &str,
        _item_refs: &[String],
    ) -> Result<Vec<String>, SourceError> {
        Err(SourceError::unsupported("playlists"))
    }

    async fn create_playlist(
        &self,
        _name: &str,
        _item_refs: &[String],
    ) -> Result<String, SourceError> {
        Err(SourceError::unsupported("playlists"))
    }

    async fn remove_from_playlist(
        &self,
        _playlist_id: &str,
        _track: &reader::Track,
        _position: usize,
    ) -> Result<(), SourceError> {
        Err(SourceError::unsupported("playlists"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cover_ref_falls_back_to_sentinel() {
        assert_eq!(cover_ref(None), reader::CoverRef::NO_COVER);
        assert_eq!(cover_ref(Some("/cache/a.jpg")), "/cache/a.jpg");
        assert_eq!(
            reader::CoverRef::parse(cover_ref(None)),
            reader::CoverRef::None
        );
    }

    /// A colon in the path would eat the cover segment of a three-part ref.
    #[test]
    fn album_ids_survive_a_colon_in_the_path() {
        let path = "/Music/Artist/Vol 1: Deluxe";
        let id = reader::CoverRef::stored_item_ref(MusicService::Nextcloud, path, None);
        assert_eq!(id, "nextcloud:/Music/Artist/Vol 1: Deluxe");

        // Art travels beside the id, as a path that parses on its own shape.
        let cached = "/home/u/.cache/kopuz/nextcloud-covers/abc.jpg";
        assert_eq!(
            reader::CoverRef::parse(cached),
            reader::CoverRef::Local(std::path::PathBuf::from(cached))
        );
    }

    #[test]
    fn client_rejects_empty_url() {
        assert!(NextcloudClient::new("", "alice", "app-pw").is_err());
    }
}
