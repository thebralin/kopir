package kz.bralin.kopir

import android.annotation.SuppressLint
import android.app.DownloadManager
import android.content.ActivityNotFoundException
import android.content.ClipData
import android.content.ClipboardManager
import android.content.ComponentName
import android.content.ContentResolver
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.database.Cursor
import android.media.MediaScannerConnection
import android.net.Uri
import android.os.Build
import android.os.Environment
import android.os.Handler
import android.os.Looper
import android.os.PowerManager
import android.provider.DocumentsContract
import android.provider.DocumentsContract.Document
import android.provider.OpenableColumns
import android.provider.Settings
import android.util.Log
import android.webkit.MimeTypeMap
import androidx.core.content.FileProvider
import org.json.JSONArray
import org.json.JSONObject
import java.io.File
import java.lang.ref.WeakReference
import java.util.UUID

/**
 * Единственная дверь между Rust и Android (вторая половина — src/android.rs).
 *
 * Методы из раздела «зовёт Rust» принимают и возвращают только строки. У действий
 * `null` значит «получилось», любой другой ответ — текст ошибки для человека.
 */
@SuppressLint("StaticFieldLeak") // здесь только контекст приложения, он живёт вместе с процессом
object Bridge {
    private const val TAG = "Kopir"
    private const val SHARE_KEEP_MS = 7L * 24 * 3600 * 1000

    private lateinit var app: Context
    private val main = Handler(Looper.getMainLooper())
    private var started = false
    private var clipStamp = 0L

    @Volatile
    var activity: WeakReference<MainActivity> = WeakReference(null)

    @JvmStatic private external fun nativeStart(data: String, downloads: String, name: String): String?
    @JvmStatic private external fun nativeStop()
    @JvmStatic private external fun nativeSockets(): String
    @JvmStatic private external fun nativeClipWanted(): Boolean
    @JvmStatic private external fun nativeClip(text: String)
    @JvmStatic external fun nativeNetworkChanged()
    @JvmStatic external fun nativeVisible(on: Boolean)
    @JvmStatic external fun nativePicked(uris: String)
    @JvmStatic external fun nativeShared(text: String, uris: String)
    @JvmStatic external fun nativeOpenPeer(peer: String)
    @JvmStatic external fun nativeActivityCreated()

    /** Поднимает узел, если он ещё не поднят. Зовут и служба, и окно: кто успеет первым. */
    @Synchronized
    fun ensureStarted(context: Context): String? {
        if (started) return null
        app = context.applicationContext
        System.loadLibrary("kopir_lib")
        val error = nativeStart(File(app.filesDir, "kopir").path, downloads().path, deviceName())
        started = error == null
        if (error != null) Log.e(TAG, "узел не запустился: $error")
        else Thread { cleanShared() }.start()
        return error
    }

    fun sockets(): List<Int> = nativeSockets().split(',').mapNotNull { it.toIntOrNull() }

    @Suppress("DEPRECATION")
    private fun downloads() = File(Environment.getExternalStoragePublicDirectory(Environment.DIRECTORY_DOWNLOADS), "Kopir")

    private fun deviceName(): String {
        val set = try { Settings.Global.getString(app.contentResolver, "device_name") } catch (_: Exception) { null }
        return set?.takeIf { it.isNotBlank() } ?: Build.MODEL ?: "Телефон"
    }

    private fun human(e: Throwable): String = when (e) {
        is SecurityException -> "нет доступа к файлу, выберите его ещё раз"
        is java.io.FileNotFoundException -> "файл перемещён или удалён"
        else -> e.localizedMessage ?: e.javaClass.simpleName
    }

    /* ---- Зовёт Rust: файлы ---- */

    /** Имя, размер и вложенность того, что стоит за адресом. */
    @JvmStatic
    fun expand(address: String): String {
        val out = JSONObject()
        try {
            val uri = Uri.parse(address)
            val items = JSONArray()
            if (DocumentsContract.isTreeUri(uri)) walkTree(uri, items) else items.put(single(uri))
            out.put("items", items)
        } catch (e: Exception) {
            Log.w(TAG, "expand", e)
            out.put("error", human(e))
        }
        return out.toString()
    }

    @JvmStatic
    fun openFd(address: String): String = try {
        val fd = app.contentResolver.openFileDescriptor(Uri.parse(address), "r")
        fd?.detachFd()?.toString() ?: "файл не открывается"
    } catch (e: Exception) {
        human(e)
    }

    private fun item(src: String?, path: String, size: Long, dir: Boolean, mtime: Long?) = JSONObject().apply {
        put("src", src ?: JSONObject.NULL)
        put("path", path)
        put("size", size)
        put("dir", dir)
        put("mtime", mtime ?: JSONObject.NULL)
    }

    private fun Cursor.text(name: String): String? = getColumnIndex(name).takeIf { it >= 0 && !isNull(it) }?.let { getString(it) }
    private fun Cursor.number(name: String): Long? = getColumnIndex(name).takeIf { it >= 0 && !isNull(it) }?.let { getLong(it) }

    /** Косая черта в имени стала бы на том конце вложенной папкой. */
    private fun clean(name: String) = name.replace('/', '_').replace('\\', '_').ifBlank { "файл" }

    private fun single(uri: Uri): JSONObject {
        val cr = app.contentResolver
        var name: String? = null
        var mtime: Long? = null
        try {
            cr.query(uri, null, null, null, null)?.use { c ->
                if (c.moveToFirst()) {
                    name = c.text(OpenableColumns.DISPLAY_NAME)
                    mtime = c.number(Document.COLUMN_LAST_MODIFIED) ?: c.number("date_modified")?.let { it * 1000 }
                }
            }
        } catch (e: Exception) {
            Log.w(TAG, "сведения о файле", e)
        }
        val file = clean(withExtension(name ?: uri.lastPathSegment ?: "файл", cr.getType(uri)))
        val size = cr.openFileDescriptor(uri, "r")?.use { it.statSize } ?: -1
        if (size >= 0) return item(uri.toString(), file, size, false, mtime?.takeIf { it > 0 })
        // Облачные файлы приходят потоком без размера и перемотки: сначала складываем их к себе.
        val copy = File(shareDir().apply { mkdirs() }, UUID.randomUUID().toString())
        (cr.openInputStream(uri) ?: throw java.io.FileNotFoundException()).use { from -> copy.outputStream().use { from.copyTo(it, 256 * 1024) } }
        return item(copy.path, file, copy.length(), false, mtime?.takeIf { it > 0 })
    }

    private fun withExtension(name: String, mime: String?): String {
        if (name.contains('.') || mime == null) return name
        return MimeTypeMap.getSingleton().getExtensionFromMimeType(mime)?.let { "$name.$it" } ?: name
    }

    private fun walkTree(tree: Uri, items: JSONArray) {
        val cr = app.contentResolver
        val rootId = DocumentsContract.getTreeDocumentId(tree)
        val rootName = cr.query(DocumentsContract.buildDocumentUriUsingTree(tree, rootId), arrayOf(Document.COLUMN_DISPLAY_NAME), null, null, null)
            ?.use { c -> if (c.moveToFirst()) c.getString(0) else null }
        val columns = arrayOf(Document.COLUMN_DOCUMENT_ID, Document.COLUMN_DISPLAY_NAME, Document.COLUMN_MIME_TYPE, Document.COLUMN_SIZE, Document.COLUMN_LAST_MODIFIED)
        val todo = ArrayDeque<Pair<String, String>>()
        val root = clean(rootName ?: "Папка")
        items.put(item(null, root, 0, true, null))
        todo.add(rootId to root)
        while (todo.isNotEmpty()) {
            val (id, path) = todo.removeFirst()
            cr.query(DocumentsContract.buildChildDocumentsUriUsingTree(tree, id), columns, null, null, null)?.use { c ->
                while (c.moveToNext()) {
                    val child = c.getString(0) ?: continue
                    val wire = "$path/${clean(c.getString(1) ?: "файл")}"
                    if (c.getString(2) == Document.MIME_TYPE_DIR) {
                        items.put(item(null, wire, 0, true, null))
                        todo.add(child to wire)
                        continue
                    }
                    val uri = DocumentsContract.buildDocumentUriUsingTree(tree, child)
                    val size = if (c.isNull(3)) cr.openFileDescriptor(uri, "r")?.use { it.statSize } ?: -1 else c.getLong(3)
                    if (size < 0) continue
                    items.put(item(uri.toString(), wire, size, false, if (c.isNull(4)) null else c.getLong(4).takeIf { it > 0 }))
                }
            }
        }
    }

    private fun shareDir() = File(app.cacheDir, "share")

    /** Копии облачных файлов нужны, пока передача может продолжиться: неделю, как и журнал докачки. */
    private fun cleanShared() {
        val old = System.currentTimeMillis() - SHARE_KEEP_MS
        shareDir().listFiles()?.filter { it.lastModified() < old }?.forEach { it.delete() }
    }

    /** Полученное сразу видно в галерее и проводнике. */
    @JvmStatic
    fun scan(path: String): String? {
        val since = System.currentTimeMillis() - 24L * 3600 * 1000
        val root = File(path)
        // У файла сохраняется прежняя дата, поэтому в общей папке смотрим на дату вложенных папок.
        val files = if (root.isFile) listOf(root)
        else if (root == downloads()) root.listFiles()?.filter { it.isFile || it.lastModified() > since }?.flatMap { it.walkTopDown().filter(File::isFile).take(2000).toList() }.orEmpty().take(5000)
        else root.walkTopDown().filter(File::isFile).take(5000).toList()
        if (files.isNotEmpty()) MediaScannerConnection.scanFile(app, files.map { it.path }.toTypedArray(), null, null)
        return null
    }

    @JvmStatic
    fun pick(directory: String): String? {
        val a = activity.get() ?: return "откройте Көпір и попробуйте снова"
        main.post { a.pick(directory == "1") }
        return null
    }

    /* ---- Зовёт Rust: открыть ---- */

    private fun launch(intent: Intent): String? = try {
        (activity.get() ?: app).startActivity(intent.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK))
        null
    } catch (_: ActivityNotFoundException) {
        "Нет приложения, которое это откроет"
    } catch (e: Exception) {
        human(e)
    }

    @JvmStatic
    fun openUrl(url: String): String? = launch(Intent(Intent.ACTION_VIEW, Uri.parse(url)))

    @JvmStatic
    fun openFile(path: String): String? {
        val f = File(path)
        if (f.isDirectory) return openDir(path)
        if (!f.exists()) return "Файл перемещён или удалён"
        val mime = MimeTypeMap.getSingleton().getMimeTypeFromExtension(f.extension.lowercase()) ?: "*/*"
        return try {
            val uri = FileProvider.getUriForFile(app, "${app.packageName}.fileprovider", f)
            launch(Intent(Intent.ACTION_VIEW).setDataAndType(uri, mime).addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION))
        } catch (e: Exception) {
            human(e)
        }
    }

    @Suppress("DEPRECATION")
    @JvmStatic
    fun openDir(path: String): String? {
        val rel = File(path).relativeToOrNull(Environment.getExternalStorageDirectory())?.path
        if (rel != null && !rel.startsWith("..")) {
            val uri = DocumentsContract.buildDocumentUri("com.android.externalstorage.documents", "primary:$rel")
            if (launch(Intent(Intent.ACTION_VIEW).setDataAndType(uri, Document.MIME_TYPE_DIR)) == null) return null
        }
        return launch(Intent(DownloadManager.ACTION_VIEW_DOWNLOADS))
    }

    /* ---- Зовёт Rust: буфер обмена ---- */

    private fun clipboard() = app.getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager

    @JvmStatic
    fun readClipboard(): String? = clipboard().primaryClip?.takeIf { it.itemCount > 0 }?.getItemAt(0)?.coerceToText(app)?.toString()

    @JvmStatic
    fun writeClipboard(text: String): String? {
        main.post {
            try {
                clipboard().setPrimaryClip(ClipData.newPlainText("Көпір", text))
            } catch (e: Exception) {
                Log.w(TAG, "буфер обмена", e)
            }
        }
        return null
    }

    /**
     * Читать буфер Android разрешает только приложению на экране и каждый раз показывает
     * это пользователю, поэтому сначала смотрим на отметку времени и читаем лишь новое.
     */
    fun checkClip() {
        if (!started || !nativeClipWanted()) return
        try {
            val about = clipboard().primaryClipDescription ?: return
            if (about.timestamp == clipStamp) return
            clipStamp = about.timestamp
            // Менеджеры паролей помечают содержимое: такое не трогаем.
            if (about.extras?.getBoolean("android.content.extra.IS_SENSITIVE") == true) return
            if (!about.hasMimeType("text/*")) return
            nativeClip(readClipboard() ?: return)
        } catch (e: Exception) {
            Log.w(TAG, "буфер обмена", e)
        }
    }

    /* ---- Зовёт Rust: служба ---- */

    @JvmStatic
    fun status(text: String, percent: String, busy: String, connected: String, keepAwake: String): String? {
        val s = KopirService.State(text, percent.toIntOrNull() ?: -1, busy == "1", connected == "1", keepAwake == "1")
        main.post { KopirService.apply(s) }
        return null
    }

    @JvmStatic
    fun notify(kind: String, id: String, title: String, text: String, extra: String): String? {
        Notes.show(app, kind, id, title, text, extra)
        return null
    }

    @JvmStatic
    fun unnotify(id: String): String? {
        Notes.hide(app, id)
        return null
    }

    private val boot get() = ComponentName(app, BootReceiver::class.java)

    @JvmStatic
    fun autostart(): String = if (app.packageManager.getComponentEnabledSetting(boot) == PackageManager.COMPONENT_ENABLED_STATE_DISABLED) "0" else "1"

    @JvmStatic
    fun setAutostart(on: String): String? {
        val state = if (on == "1") PackageManager.COMPONENT_ENABLED_STATE_ENABLED else PackageManager.COMPONENT_ENABLED_STATE_DISABLED
        app.packageManager.setComponentEnabledSetting(boot, state, PackageManager.DONT_KILL_APP)
        return null
    }

    @JvmStatic
    fun batteryOk(): String {
        val pm = app.getSystemService(Context.POWER_SERVICE) as PowerManager
        return if (pm.isIgnoringBatteryOptimizations(app.packageName)) "1" else "0"
    }

    @SuppressLint("BatteryLife") // без этого Android усыпляет связь: ради неё приложение и нужно
    @JvmStatic
    fun askBattery(): String? {
        val ask = Intent(Settings.ACTION_REQUEST_IGNORE_BATTERY_OPTIMIZATIONS, Uri.parse("package:${app.packageName}"))
        return if (launch(ask) == null) null else launch(Intent(Settings.ACTION_IGNORE_BATTERY_OPTIMIZATION_SETTINGS))
    }

    /** Полное выключение: связь, служба, окно, процесс. */
    @JvmStatic
    fun quit(): String? {
        main.post {
            if (started) nativeStop()
            app.stopService(Intent(app, KopirService::class.java))
            activity.get()?.finishAndRemoveTask()
            main.postDelayed({ android.os.Process.killProcess(android.os.Process.myPid()) }, 400)
        }
        return null
    }

    /** Окно не удалось пересоздать: начинаем с чистого процесса. Службу Android поднимет сам. */
    @JvmStatic
    fun restart(): String? {
        main.post {
            app.packageManager.getLaunchIntentForPackage(app.packageName)?.let {
                app.startActivity(it.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_CLEAR_TASK))
            }
            Runtime.getRuntime().exit(0)
        }
        return null
    }

    fun ownUri(uri: Uri) = uri.scheme != ContentResolver.SCHEME_CONTENT || uri.authority?.startsWith(app.packageName) == true
}
