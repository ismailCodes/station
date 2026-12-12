package dev.phonestation.v2

import android.content.ContentProvider
import android.content.ContentValues
import android.database.Cursor
import android.database.MatrixCursor
import android.net.Uri
import android.os.ParcelFileDescriptor
import android.provider.OpenableColumns
import java.io.File
import java.io.FileNotFoundException
import java.util.LinkedHashMap
import java.util.concurrent.atomic.AtomicLong

/**
 * Station v3 Zero-Dependency ContentProvider (`content://dev.phonestation.v2.files/<id>`).
 * Serves queued upload files to GeckoView's isolated content process in `onFilePrompt` without
 * hitting Android 13+ `FileUriExposedException` (`S-06`).
 */
class StationFileProvider : ContentProvider() {

    companion object {
        const val AUTHORITY = "dev.phonestation.v2.files"
        const val MAX_REGISTERED_FILES = 64
        private val seq = AtomicLong(1L)
        private val registry = object : LinkedHashMap<String, File>(MAX_REGISTERED_FILES + 1, 0.75f, false) {
            override fun removeEldestEntry(eldest: MutableMap.MutableEntry<String, File>?): Boolean {
                return size > MAX_REGISTERED_FILES
            }
        }

        internal fun registerFileSegment(file: File): String {
            val id = "f${seq.incrementAndGet()}_${file.name.replace(Regex("[^a-zA-Z0-9._-]"), "_")}"
            synchronized(registry) {
                registry[id] = file
            }
            return id
        }

        fun registerFile(file: File): Uri {
            val id = registerFileSegment(file)
            return Uri.parse("content://$AUTHORITY/$id")
        }

        internal fun registrySize(): Int = synchronized(registry) { registry.size }

        internal fun clearRegistryForTest() {
            synchronized(registry) { registry.clear() }
        }

        internal fun resolveSegment(seg: String): File? {
            return synchronized(registry) {
                registry[seg]?.takeIf { it.exists() && it.isFile }
            }
        }

        private fun resolve(uri: Uri): File? {
            val seg = uri.lastPathSegment ?: return null
            return resolveSegment(seg)
        }
    }

    override fun onCreate(): Boolean = true

    override fun openFile(uri: Uri, mode: String): ParcelFileDescriptor {
        val f = resolve(uri) ?: throw FileNotFoundException("Unknown or missing Station file URI: $uri")
        return ParcelFileDescriptor.open(f, ParcelFileDescriptor.MODE_READ_ONLY)
    }

    override fun query(
        uri: Uri,
        projection: Array<out String>?,
        selection: String?,
        selectionArgs: Array<out String>?,
        sortOrder: String?
    ): Cursor? {
        val f = resolve(uri) ?: return null
        val cols = projection ?: arrayOf(OpenableColumns.DISPLAY_NAME, OpenableColumns.SIZE, "_data")
        val cursor = MatrixCursor(cols, 1)
        val row = Array<Any?>(cols.size) { idx ->
            when (cols[idx]) {
                OpenableColumns.DISPLAY_NAME -> f.name
                OpenableColumns.SIZE -> f.length()
                "_data" -> f.absolutePath
                else -> null
            }
        }
        cursor.addRow(row)
        return cursor
    }

    override fun getType(uri: Uri): String {
        val name = resolve(uri)?.name?.lowercase().orEmpty()
        return when {
            name.endsWith(".mp4") -> "video/mp4"
            name.endsWith(".mov") -> "video/quicktime"
            name.endsWith(".jpg") || name.endsWith(".jpeg") -> "image/jpeg"
            name.endsWith(".png") -> "image/png"
            name.endsWith(".webp") -> "image/webp"
            name.endsWith(".pdf") -> "application/pdf"
            else -> "application/octet-stream"
        }
    }

    override fun insert(uri: Uri, values: ContentValues?): Uri? = null
    override fun delete(uri: Uri, selection: String?, selectionArgs: Array<out String>?): Int = 0
    override fun update(uri: Uri, values: ContentValues?, selection: String?, selectionArgs: Array<out String>?): Int = 0
}
