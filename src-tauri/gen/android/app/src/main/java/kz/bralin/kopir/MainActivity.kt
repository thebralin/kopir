package kz.bralin.kopir

import android.Manifest
import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.content.Intent
import android.graphics.Color
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.util.Log
import android.view.View
import android.widget.Toast
import androidx.activity.OnBackPressedCallback
import androidx.activity.SystemBarStyle
import androidx.activity.enableEdgeToEdge
import androidx.activity.result.contract.ActivityResultContracts
import androidx.core.content.IntentCompat
import androidx.core.view.ViewCompat
import androidx.core.view.WindowInsetsCompat
import java.lang.ref.WeakReference

class MainActivity : TauriActivity() {
    private val files = registerForActivityResult(ActivityResultContracts.OpenMultipleDocuments()) { picked(it) }
    private val folder = registerForActivityResult(ActivityResultContracts.OpenDocumentTree()) { picked(listOfNotNull(it)) }
    private val permissions = registerForActivityResult(ActivityResultContracts.RequestMultiplePermissions()) { }
    private val clipWatch = ClipboardManager.OnPrimaryClipChangedListener { if (hasWindowFocus()) Bridge.checkClip() }

    override fun onCreate(savedInstanceState: Bundle?) {
        enableEdgeToEdge(SystemBarStyle.dark(Color.TRANSPARENT), SystemBarStyle.dark(Color.TRANSPARENT))
        Bridge.activity = WeakReference(this)
        // Узел нужен окну сразу, поэтому не ждём, пока Android дойдёт до службы.
        Bridge.ensureStarted(this)?.let { Toast.makeText(this, "Көпір не запустился: $it", Toast.LENGTH_LONG).show() }
        KopirService.start(this)
        super.onCreate(savedInstanceState)

        // Страница рисуется между системными панелями и поднимается над клавиатурой.
        ViewCompat.setOnApplyWindowInsetsListener(findViewById<View>(android.R.id.content)) { v, insets ->
            val i = insets.getInsets(WindowInsetsCompat.Type.systemBars() or WindowInsetsCompat.Type.displayCutout() or WindowInsetsCompat.Type.ime())
            v.setPadding(i.left, i.top, i.right, i.bottom)
            WindowInsetsCompat.CONSUMED
        }
        // Сюда доходит только «назад» с первого экрана: сворачиваемся, а не закрываемся.
        onBackPressedDispatcher.addCallback(this, object : OnBackPressedCallback(true) {
            override fun handleOnBackPressed() {
                moveTaskToBack(true)
            }
        })
        Bridge.nativeActivityCreated()

        val fromHistory = intent.flags and Intent.FLAG_ACTIVITY_LAUNCHED_FROM_HISTORY != 0
        if (savedInstanceState == null && !fromHistory) take(intent)
        askPermissions()
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        setIntent(intent)
        take(intent)
    }

    /** «Поделиться» из другого приложения или нажатое уведомление. */
    private fun take(intent: Intent) {
        intent.getStringExtra(PEER)?.let { Bridge.nativeOpenPeer(it) }
        val uris: List<Uri> = when (intent.action) {
            Intent.ACTION_SEND -> listOfNotNull(IntentCompat.getParcelableExtra(intent, Intent.EXTRA_STREAM, Uri::class.java))
            Intent.ACTION_SEND_MULTIPLE -> IntentCompat.getParcelableArrayListExtra(intent, Intent.EXTRA_STREAM, Uri::class.java).orEmpty().filterNotNull()
            else -> return
        }
        // Чужое приложение не должно подсунуть нам наши же файлы или путь мимо системы доступа.
        val good = uris.filterNot { Bridge.ownUri(it) }
        if (good.isNotEmpty()) {
            val grant = ClipData.newRawUri("files", good.first())
            good.drop(1).forEach { grant.addItem(ClipData.Item(it)) }
            KopirService.start(this, grant)
            Bridge.nativeShared("", good.joinToString("\n"))
        } else if (uris.isEmpty()) {
            val text = intent.getCharSequenceExtra(Intent.EXTRA_TEXT)?.toString().orEmpty()
            if (text.isNotBlank()) Bridge.nativeShared(text, "")
        } else {
            Toast.makeText(this, "Это приложение не дало доступа к файлу", Toast.LENGTH_LONG).show()
        }
    }

    fun pick(directory: Boolean) {
        try {
            if (directory) folder.launch(null) else files.launch(arrayOf("*/*"))
        } catch (e: Exception) {
            Log.w("Kopir", "выбор файлов", e)
            Toast.makeText(this, "На телефоне нет приложения для выбора файлов", Toast.LENGTH_LONG).show()
            Bridge.nativePicked("")
        }
    }

    private fun picked(uris: List<Uri>) {
        // Постоянный доступ нужен докачке: передача может продолжиться и после перезапуска.
        val held = contentResolver.persistedUriPermissions
        if (held.size + uris.size > 400) {
            held.sortedBy { it.persistedTime }.take(200).forEach { contentResolver.releasePersistableUriPermission(it.uri, Intent.FLAG_GRANT_READ_URI_PERMISSION) }
        }
        uris.take(200).forEach {
            try {
                contentResolver.takePersistableUriPermission(it, Intent.FLAG_GRANT_READ_URI_PERMISSION)
            } catch (e: SecurityException) {
                Log.i("Kopir", "постоянного доступа нет: $it")
            }
        }
        Bridge.nativePicked(uris.joinToString("\n"))
    }

    private fun askPermissions() {
        val want = when {
            Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU -> Manifest.permission.POST_NOTIFICATIONS
            Build.VERSION.SDK_INT <= Build.VERSION_CODES.Q -> Manifest.permission.WRITE_EXTERNAL_STORAGE
            else -> return
        }
        if (checkSelfPermission(want) != android.content.pm.PackageManager.PERMISSION_GRANTED) permissions.launch(arrayOf(want))
    }

    private fun clipboard() = getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager

    override fun onStart() {
        super.onStart()
        Bridge.nativeVisible(true)
        clipboard().addPrimaryClipChangedListener(clipWatch)
    }

    override fun onStop() {
        clipboard().removePrimaryClipChangedListener(clipWatch)
        Bridge.nativeVisible(false)
        super.onStop()
    }

    override fun onWindowFocusChanged(hasFocus: Boolean) {
        super.onWindowFocusChanged(hasFocus)
        if (hasFocus) Bridge.checkClip()
    }

    companion object {
        const val PEER = "peer"
    }
}
