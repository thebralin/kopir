package kz.bralin.kopir

import android.annotation.SuppressLint
import android.app.Service
import android.content.BroadcastReceiver
import android.content.ClipData
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.net.ConnectivityManager
import android.net.Network
import android.net.NetworkCapabilities
import android.net.NetworkRequest
import android.net.wifi.WifiManager
import android.os.Build
import android.os.Handler
import android.os.IBinder
import android.os.Looper
import android.os.ParcelFileDescriptor
import android.os.PowerManager
import android.util.Log
import androidx.core.app.ServiceCompat
import androidx.core.content.ContextCompat

/** Держит связь, пока окна нет: узел живёт в этом процессе, служба не даёт системе его убрать. */
class KopirService : Service() {
    data class State(
        val text: String = "Запускаюсь",
        val percent: Int = -1,
        val busy: Boolean = false,
        val connected: Boolean = false,
        val keepAwake: Boolean = true,
    )

    private val main = Handler(Looper.getMainLooper())
    private val rebind = Runnable { bindSockets() }
    private lateinit var net: ConnectivityManager
    private lateinit var cpu: PowerManager.WakeLock
    private lateinit var radio: WifiManager.WifiLock
    private lateinit var multicast: WifiManager.MulticastLock
    private var watching = false
    private var wifi: Network? = null
    private var bound = false

    override fun onBind(intent: Intent?): IBinder? = null

    @Suppress("DEPRECATION")
    override fun onCreate() {
        super.onCreate()
        self = this
        Notes.channels(this)
        net = getSystemService(Context.CONNECTIVITY_SERVICE) as ConnectivityManager
        val wm = applicationContext.getSystemService(Context.WIFI_SERVICE) as WifiManager
        cpu = (getSystemService(Context.POWER_SERVICE) as PowerManager).newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "kopir:link").apply { setReferenceCounted(false) }
        radio = wm.createWifiLock(WifiManager.WIFI_MODE_FULL_HIGH_PERF, "kopir:link").apply { setReferenceCounted(false) }
        // Без него Wi-Fi выбрасывает широковещательные пакеты, и устройства друг друга не видят.
        multicast = wm.createMulticastLock("kopir:find").apply { setReferenceCounted(false) }
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        // Показать уведомление нужно раньше всего остального, иначе Android закроет приложение.
        val shown = foreground()
        if (intent?.action == STOP) {
            if (Bridge.ensureStarted(this) == null) Bridge.quit()
            return START_NOT_STICKY
        }
        if (!shown || Bridge.ensureStarted(this) != null) {
            stopSelf()
            return START_NOT_STICKY
        }
        if (!watching) {
            watching = true
            multicast.acquire()
            watchNetwork()
        }
        locks()
        return START_STICKY
    }

    private fun foreground(): Boolean = try {
        val type = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) ServiceInfo.FOREGROUND_SERVICE_TYPE_CONNECTED_DEVICE else 0
        ServiceCompat.startForeground(this, Notes.LINK_ID, Notes.link(this, state), type)
        true
    } catch (e: Exception) {
        Log.w(TAG, "служба не вышла на передний план", e)
        false
    }

    /** Процессор не спит, только когда есть ради чего: передача или Wi-Fi со своими устройствами. */
    @SuppressLint("WakelockTimeout")
    private fun locks() {
        val need = state.busy || (state.keepAwake && (wifi != null || state.connected))
        if (need && !cpu.isHeld) {
            cpu.acquire()
            radio.acquire()
        } else if (!need && cpu.isHeld) {
            cpu.release()
            radio.release()
        }
    }

    private val wifiWatch = object : ConnectivityManager.NetworkCallback() {
        override fun onAvailable(network: Network) {
            main.post { wifi = network; changed() }
        }

        override fun onLost(network: Network) {
            main.post { if (wifi == network) wifi = null; changed() }
        }
    }

    private val defaultWatch = object : ConnectivityManager.NetworkCallback() {
        override fun onAvailable(network: Network) { main.post { changed() } }
        override fun onLost(network: Network) { main.post { changed() } }
    }

    private fun watchNetwork() {
        net.registerNetworkCallback(NetworkRequest.Builder().addTransportType(NetworkCapabilities.TRANSPORT_WIFI).build(), wifiWatch)
        net.registerDefaultNetworkCallback(defaultWatch)
    }

    private fun changed() {
        locks()
        main.removeCallbacks(rebind)
        main.postDelayed(rebind, 300)
    }

    /**
     * Если основная сеть — мобильная или VPN, пакеты для соседей по Wi-Fi уходят не туда.
     * Тогда привязываем сокеты к Wi-Fi. В обычной домашней сети ничего не трогаем.
     */
    private fun bindSockets() {
        val target = wifi
        val caps = net.activeNetwork?.let { net.getNetworkCapabilities(it) }
        val direct = caps != null && !caps.hasTransport(NetworkCapabilities.TRANSPORT_VPN) &&
            (caps.hasTransport(NetworkCapabilities.TRANSPORT_WIFI) || caps.hasTransport(NetworkCapabilities.TRANSPORT_ETHERNET))
        if (target != null && (bound || !direct)) {
            for (fd in Bridge.sockets()) {
                try {
                    ParcelFileDescriptor.fromFd(fd).use { target.bindSocket(it.fileDescriptor) }
                    bound = true
                } catch (e: Exception) {
                    // VPN может запрещать обход: тогда остаётся то, что пропустит он сам.
                    Log.w(TAG, "сокет не привязался к Wi-Fi", e)
                }
            }
        }
        Bridge.nativeNetworkChanged()
    }

    override fun onDestroy() {
        if (watching) {
            net.unregisterNetworkCallback(wifiWatch)
            net.unregisterNetworkCallback(defaultWatch)
            multicast.release()
        }
        if (cpu.isHeld) cpu.release()
        if (radio.isHeld) radio.release()
        main.removeCallbacks(rebind)
        self = null
        super.onDestroy()
    }

    companion object {
        private const val TAG = "Kopir"
        const val STOP = "kz.bralin.kopir.STOP"
        private var self: KopirService? = null
        private var state = State()

        /** `grant`: доступ к файлам из «Поделиться» переходит к службе и не пропадёт вместе с окном. */
        fun start(c: Context, grant: ClipData? = null) {
            val i = Intent(c, KopirService::class.java)
            if (grant != null) {
                i.clipData = grant
                i.addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
            }
            try {
                ContextCompat.startForegroundService(c, i)
            } catch (e: Exception) {
                Log.w(TAG, "служба не запустилась", e)
            }
        }

        fun apply(s: State) {
            if (s == state) return
            state = s
            val me = self ?: return
            Notes.update(me, s)
            me.locks()
        }
    }
}

/** После обновления и перезагрузки связь поднимается сама, если это не выключили в настройках. */
class BootReceiver : BroadcastReceiver() {
    override fun onReceive(context: Context, intent: Intent) {
        if (intent.action == Intent.ACTION_BOOT_COMPLETED || intent.action == Intent.ACTION_MY_PACKAGE_REPLACED) KopirService.start(context)
    }
}
