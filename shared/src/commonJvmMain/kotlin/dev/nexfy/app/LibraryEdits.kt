package dev.nexfy.app

import androidx.compose.runtime.mutableStateMapOf
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.launch
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import uniffi.nexfy_core.Playlist

/** A short message over the dock; removals carry a way back. */
data class Notice(val id: Long, val message: String, val undo: (() -> Unit)? = null)

/**
 * Changes to the user's Spotify library: likes, saved albums and
 * playlists, and playlist contents. Likes show at once and are undone if
 * Spotify refuses; [version] moves after each change so screens reload.
 */
class LibraryEdits(private val app: NexfyServices, private val scope: CoroutineScope) {
    private val core get() = app.core

    private val _version = MutableStateFlow(0)

    /** Moves after every change that went through. */
    val version: StateFlow<Int> = _version

    private val _notice = MutableStateFlow<Notice?>(null)

    /** What the last change said, until it times out or is dismissed. */
    val notice: StateFlow<Notice?> = _notice

    /** Whether a URI (song, album, playlist) is saved, once known. */
    val saved = mutableStateMapOf<String, Boolean>()

    // The rest is touched on the main thread only, as [saved] is.

    /** What Spotify last said or took for each URI; [saved] runs ahead of it while a change is on its way. */
    private val confirmed = HashMap<String, Boolean>()

    /** Changes of each URI still on their way to Spotify. */
    private val unsettled = HashMap<String, Int>()

    /** When each URI was last asked ([elapsedRealtimeMs]). */
    private val askedAt = HashMap<String, Long>()

    /** Moves with each change made here; [touched] keeps it per URI. */
    private var changes = 0L
    private val touched = HashMap<String, Long>()

    /** Changes reach Spotify one at a time, in the order they were made. */
    private val order = Mutex()

    /**
     * Looks up the URIs not known yet, and those last asked long ago, so a
     * like made on another device shows here too. A URI with a change on
     * its way keeps what the change shows.
     */
    suspend fun load(uris: List<String>) {
        val now = elapsedRealtimeMs()
        val ask = uris.distinct().filter { uri ->
            uri !in unsettled && (uri !in saved || askedAt[uri]?.let { now - it >= RECHECK_MS } != false)
        }
        if (ask.isEmpty()) return
        val asked = changes
        try {
            val answers = core.saved(ask)
            val at = elapsedRealtimeMs()
            answers.forEachIndexed { i, on ->
                val uri = ask[i]
                // Changed here while Spotify answered: the answer is older than the change.
                if ((touched[uri] ?: -1L) > asked || uri in unsettled) return@forEachIndexed
                confirmed[uri] = on
                saved[uri] = on
                askedAt[uri] = at
            }
        } catch (_: Exception) {
            // Unknown stays unknown: the toggle then reads as not saved.
        }
    }

    /** Saves or removes; a removal can be undone from its notice. */
    fun setSaved(uri: String, on: Boolean, done: String) {
        saved[uri] = on
        touched[uri] = ++changes
        unsettled[uri] = (unsettled[uri] ?: 0) + 1
        change(
            done,
            settle = { took ->
                if (took) {
                    confirmed[uri] = on
                    askedAt[uri] = elapsedRealtimeMs()
                }
                val left = (unsettled[uri] ?: 1) - 1
                if (left > 0) {
                    unsettled[uri] = left
                } else {
                    unsettled.remove(uri)
                    // The last change refused: back to what Spotify has, not to
                    // what an earlier change (maybe refused too) had shown.
                    if (!took) confirmed[uri]?.let { saved[uri] = it } ?: saved.remove(uri)
                }
            },
            back = if (on) null else ({ setSaved(uri, true, "Restaurado") }),
        ) {
            core.setSaved(listOf(uri), on)
        }
    }

    fun addTo(playlist: Playlist, uris: List<String>) =
        change(if (uris.size == 1) "Adicionada a ${playlist.name}" else "${uris.size} músicas adicionadas a ${playlist.name}") {
            core.addToPlaylist(playlist.id, uris, null)
        }

    /** [position]: where it was, so undoing puts it back there. */
    fun removeFrom(playlistId: String, uri: String, position: Int?) =
        change("Removida da playlist", back = {
            change("Restaurada na playlist") { core.addToPlaylist(playlistId, listOf(uri), position?.toUInt()) }
        }) {
            core.removeFromPlaylist(playlistId, listOf(uri))
        }

    fun edit(playlistId: String, name: String, description: String) =
        change("Playlist atualizada") { core.editPlaylist(playlistId, name, description) }

    /** Creates a private playlist, then [then] with it. */
    fun create(name: String, then: (Playlist) -> Unit = {}) {
        scope.launch {
            val playlist = try {
                order.withLock { core.createPlaylist(name, "") }
            } catch (e: Exception) {
                say(e.message ?: "Não deu para criar a playlist")
                return@launch
            }
            _version.value++
            say("Playlist criada: ${playlist.name}")
            then(playlist)
        }
    }

    fun dismiss(id: Long) {
        if (_notice.value?.id == id) _notice.value = null
    }

    /**
     * [settle] hears whether Spotify took it, to put the screen right if
     * not; [back] is the user's "Desfazer". One at a time: two quick taps on
     * one heart raced to Spotify, and the one that lost there could be the
     * one the screen kept.
     */
    private fun change(done: String, settle: (Boolean) -> Unit = {}, back: (() -> Unit)? = null, action: suspend () -> Unit) {
        scope.launch {
            val took = try {
                order.withLock { action() }
                true
            } catch (e: Exception) {
                say(e.message ?: "Não deu para mudar")
                false
            }
            settle(took)
            if (took) {
                _version.value++
                say(done, back)
            }
        }
    }

    /** Tell something over the dock, from outside the library (a refused command). */
    fun tell(message: String) = say(message)

    private fun say(message: String, back: (() -> Unit)? = null) {
        _notice.value = Notice(System.nanoTime(), message, back)
    }

    private companion object {
        /** As long as the core keeps a library read before asking Spotify again. */
        const val RECHECK_MS = 10 * 60_000L
    }
}
