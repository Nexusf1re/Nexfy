package dev.nexfy.app

import coil3.PlatformContext
import java.io.File
import java.io.FileOutputStream
import java.io.OutputStream
import java.nio.file.AtomicMoveNotSupportedException
import java.nio.file.Files
import java.nio.file.StandardCopyOption

/**
 * The small settings store the library and the appearance options keep:
 * what SharedPreferences gave the Android app, narrowed to the calls
 * it actually makes, so the desktop can answer them from a file.
 */
interface Prefs {
    fun string(key: String): String?
    fun putString(key: String, value: String?)
    fun boolean(key: String, fallback: Boolean): Boolean
    fun putBoolean(key: String, value: Boolean)
    fun long(key: String, fallback: Long): Long
    fun putLong(key: String, value: Long)
    fun strings(key: String): Set<String>
    fun putStrings(key: String, value: Set<String>)
}

/** The store called [name], created on first use. */
expect fun openPrefs(context: PlatformContext, name: String): Prefs

/**
 * Writes [file] whole through [write], beside it first and then moved over
 * it in one step: a crash mid-write leaves the old file as it was, never
 * half of the new one. File.renameTo cannot do this on Windows, which
 * refuses to rename over a file that exists; deleting it first left a
 * moment with no file at all. [sync] also waits for the disk, for what a
 * power cut must not take.
 */
fun replaceFile(file: File, sync: Boolean = false, write: (OutputStream) -> Unit) {
    val temporary = File(file.parentFile, file.name + ".new")
    FileOutputStream(temporary).use { out ->
        write(out)
        out.flush()
        if (sync) out.fd.sync()
    }
    try {
        Files.move(temporary.toPath(), file.toPath(), StandardCopyOption.REPLACE_EXISTING, StandardCopyOption.ATOMIC_MOVE)
    } catch (_: AtomicMoveNotSupportedException) {
        Files.move(temporary.toPath(), file.toPath(), StandardCopyOption.REPLACE_EXISTING)
    }
}
