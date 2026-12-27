package kz.bralin.kopir

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.Context
import android.content.Intent
import android.net.Uri
import androidx.core.app.NotificationCompat

/** Уведомления: постоянное от службы, обычные и те, что ждут ответа. */
object Notes {
    const val LINK_ID = 1
    private const val LINK = "link"
    private const val MSG = "msg"
    private const val ASK = "ask"

    private fun manager(c: Context) = c.getSystemService(Context.NOTIFICATION_SERVICE) as NotificationManager

    fun channels(c: Context) {
        manager(c).createNotificationChannels(
            listOf(
                NotificationChannel(LINK, "Связь с устройствами", NotificationManager.IMPORTANCE_LOW).apply { setShowBadge(false) },
                NotificationChannel(MSG, "Файлы и сообщения", NotificationManager.IMPORTANCE_DEFAULT),
                NotificationChannel(ASK, "Запросы на подключение", NotificationManager.IMPORTANCE_HIGH),
            )
        )
    }

    private const val FLAGS = PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT

    private fun open(c: Context, peer: String = ""): PendingIntent {
        val i = Intent(c, MainActivity::class.java).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_SINGLE_TOP)
        if (peer.isNotEmpty()) i.putExtra(MainActivity.PEER, peer)
        return PendingIntent.getActivity(c, peer.hashCode(), i, FLAGS)
    }

    fun link(c: Context, s: KopirService.State): Notification {
        val stop = PendingIntent.getService(c, 0, Intent(c, KopirService::class.java).setAction(KopirService.STOP), FLAGS)
        val b = NotificationCompat.Builder(c, LINK)
            .setSmallIcon(R.drawable.ic_stat)
            .setContentTitle("Көпір")
            .setContentText(s.text)
            .setContentIntent(open(c))
            .setOngoing(true)
            .setOnlyAlertOnce(true)
            .setShowWhen(false)
            .setSilent(true)
            .setForegroundServiceBehavior(NotificationCompat.FOREGROUND_SERVICE_IMMEDIATE)
            .addAction(0, "Выключить", stop)
        if (s.percent >= 0) b.setProgress(100, s.percent, false)
        return b.build()
    }

    fun update(c: Context, s: KopirService.State) = manager(c).notify(LINK_ID, link(c, s))

    fun show(c: Context, kind: String, id: String, title: String, text: String, extra: String) {
        val tap = if (kind == "url") PendingIntent.getActivity(c, id.hashCode(), Intent(Intent.ACTION_VIEW, Uri.parse(extra)).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK), FLAGS)
        else open(c, extra)
        val b = NotificationCompat.Builder(c, if (kind == "ask") ASK else MSG)
            .setSmallIcon(R.drawable.ic_stat)
            .setContentTitle(title)
            .setContentText(text)
            .setStyle(NotificationCompat.BigTextStyle().bigText(text))
            .setContentIntent(tap)
            .setAutoCancel(true)
            .setVisibility(NotificationCompat.VISIBILITY_PRIVATE)
        if (kind == "ask") b.setPriority(NotificationCompat.PRIORITY_HIGH)
        manager(c).notify(id, 0, b.build())
    }

    fun hide(c: Context, id: String) = manager(c).cancel(id, 0)
}
