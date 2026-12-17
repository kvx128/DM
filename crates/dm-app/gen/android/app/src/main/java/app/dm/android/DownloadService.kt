package app.dm.android

import android.Manifest
import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.content.pm.ServiceInfo
import android.os.Build
import android.os.Handler
import android.os.IBinder
import android.os.Looper
import android.util.Log

/**
 * dm: keeps dm running while it downloads and isn't on the screen. Android pauses an
 * app it can't see, and may end it; a foreground service, with its notification
 * ("2 downloading · 41.5 Mbit/s"), keeps it going. The Rust side (crates/dm-app/src/
 * android.rs) calls [update] when that text changes, and with null once nothing runs.
 */
class DownloadService : Service() {
  companion object {
    private const val CHANNEL = "downloads"
    private const val ID = 1
    /** What the notification says; null once nothing downloads. Main thread only. */
    private var text: String? = null
    private var started = false
    private var asked = false

    @JvmStatic
    fun update(context: Context, text: String?, channelName: String) {
      val app = context.applicationContext
      Handler(Looper.getMainLooper()).post { onMain(app, text, channelName) }
    }

    private fun onMain(ctx: Context, text: String?, channelName: String) {
      this.text = text
      if (text == null) {
        if (started) ctx.stopService(Intent(ctx, DownloadService::class.java))
        started = false
        return
      }
      val nm = ctx.getSystemService(NotificationManager::class.java)
      if (Build.VERSION.SDK_INT >= 26) {
        // Made again each time: that only renames it (the language may have changed).
        nm.createNotificationChannel(NotificationChannel(CHANNEL, channelName, NotificationManager.IMPORTANCE_LOW))
      }
      if (started) {
        nm.notify(ID, notification(ctx, text))
        return
      }
      askToNotify(ctx)
      try {
        if (Build.VERSION.SDK_INT >= 26) ctx.startForegroundService(Intent(ctx, DownloadService::class.java))
        else ctx.startService(Intent(ctx, DownloadService::class.java))
        started = true
      } catch (e: Exception) {
        // From Android 12 a foreground service can't start while the app is in the
        // background (a download the schedule started, say), nor, from Android 15,
        // once its six hours a day are spent; dm tries again at the next change.
        Log.w("dm", "can't keep downloading in the background: $e")
      }
    }

    /** From Android 13 the notification shows only with the user's leave: asked once,
     *  as the first download starts, with dm on the screen. It runs without it too. */
    private fun askToNotify(ctx: Context) {
      if (asked || Build.VERSION.SDK_INT < 33) return
      if (ctx.checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) == PackageManager.PERMISSION_GRANTED) return
      val activity = MainActivity.shown ?: return
      asked = true
      activity.requestPermissions(arrayOf(Manifest.permission.POST_NOTIFICATIONS), 1)
    }

    private fun notification(ctx: Context, text: String): Notification {
      val open = PendingIntent.getActivity(
        ctx, 0,
        Intent(ctx, MainActivity::class.java).addFlags(Intent.FLAG_ACTIVITY_SINGLE_TOP),
        PendingIntent.FLAG_IMMUTABLE
      )
      @Suppress("DEPRECATION")
      val b = if (Build.VERSION.SDK_INT >= 26) Notification.Builder(ctx, CHANNEL) else Notification.Builder(ctx)
      b.setSmallIcon(android.R.drawable.stat_sys_download)
        .setContentTitle(text)
        .setContentIntent(open)
        .setOngoing(true)
        .setOnlyAlertOnce(true)
        .setShowWhen(false)
      if (Build.VERSION.SDK_INT >= 31) b.setForegroundServiceBehavior(Notification.FOREGROUND_SERVICE_IMMEDIATE)
      return b.build()
    }
  }

  override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
    // Android requires startForeground soon after startForegroundService, even if
    // nothing is left to download by now: then it stops at once.
    val n = notification(this, text ?: "dm")
    if (Build.VERSION.SDK_INT >= 29) startForeground(ID, n, ServiceInfo.FOREGROUND_SERVICE_TYPE_DATA_SYNC)
    else startForeground(ID, n)
    if (text == null) {
      started = false
      stopSelf()
    }
    return START_NOT_STICKY
  }

  /** Android 15 and later: a data-sync service's six hours in a day are up. */
  override fun onTimeout(startId: Int, fgsType: Int) {
    Log.w("dm", "Android's time for downloading in the background is up for today")
    started = false
    stopSelf()
  }

  override fun onDestroy() {
    started = false
    super.onDestroy()
  }

  override fun onBind(intent: Intent?): IBinder? = null
}
