package dev.nexfy.app.playback

import dev.nexfy.app.elapsedRealtimeMs
import dev.nexfy.app.Listen
import uniffi.nexfy_core.TrackInfo

/**
 * Times how long each song plays on this phone, from the snapshots the
 * bridge folds core events into. A song counts once it played [MIN_MS]
 * (Spotify's own threshold for a stream); it is reported again whenever it
 * played on since, so the log holds the time actually listened.
 */
class ListenTracker {
    /** Receives each counted song; called on core threads. */
    @Volatile
    var onListen: ((Listen) -> Unit)? = null

    private var track: TrackInfo? = null
    private var startedAt = 0L
    private var listened = 0L
    private var reported = 0L

    /** The playlist or album it was played from, for the stats. */
    private var context: String? = null

    /** [elapsedRealtimeMs] since when the song has been playing; null while it is not. */
    private var since: Long? = null

    /** The snapshot before this one, and the furthest the song got while it played. */
    private var last: PlaybackSnapshot? = null
    private var reached = 0L

    @Synchronized
    fun update(s: PlaybackSnapshot) {
        val now = elapsedRealtimeMs()
        since?.let { listened += now - it }
        since = null
        last?.takeIf { it.playing && !it.loading && it.track?.uri == s.track?.uri }?.let {
            reached = maxOf(reached, it.currentPositionMs(now))
        }
        last = s
        val position = s.currentPositionMs(now)
        // The same song from the top again (repeat one, or "previous" well
        // into it) is another listen: one entry for both counted one play.
        // Only a playing snapshot says where it is; a loading one still
        // carries the position it started from.
        val again = s.track != null && s.track?.uri == track?.uri && s.playing && !s.loading &&
            listened >= MIN_MS && position < RESTART_MS && reached - position > RESTART_MS
        if (s.track?.uri != track?.uri || again) {
            report()
            track = s.track
            context = s.queue.contextUri
            startedAt = System.currentTimeMillis()
            listened = 0
            reported = 0
            reached = position
        }
        if (track != null && s.playing) since = now
        // Pauses and seeks report too, so little is lost if the app is killed.
        report()
    }

    private fun report() {
        val t = track ?: return
        if (listened < MIN_MS || listened - reported < 1_000) return
        reported = listened
        onListen?.invoke(
            Listen(
                t.uri, t.title, t.artists, emptyList(), t.album, t.coverUrl, startedAt, listened,
                contextUri = context, durationMs = t.durationMs.toLong(),
            ),
        )
    }

    private companion object {
        const val MIN_MS = 30_000L

        /** How near the top a song must start again, and how far back it must jump, to count as played again. */
        const val RESTART_MS = 5_000L
    }
}
