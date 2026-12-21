package dev.cadence.android

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.os.Build
import android.os.IBinder
import android.os.PowerManager
import androidx.core.app.NotificationCompat
import androidx.core.app.NotificationManagerCompat
import androidx.core.app.ServiceCompat
import androidx.core.content.ContextCompat

/**
 * Keeps Cadence running while downloads.rs works through its queue, so
 * downloads carry on with the screen off or in the background. Swiped away
 * from recent apps, Cadence closes, and they carry on when it's opened again
 * (stopWithTask in the manifest). Android only allows this for an app showing
 * a notification: it says what's downloading, how far along, and has a
 * Cancel button. Rust sends `update` as things change (and every second
 * while downloading); Cancel is passed back as the answer to the next one.
 */
class DownloadService : Service() {
    override fun onBind(intent: Intent?): IBinder? = null

    override fun onCreate() {
        super.onCreate()
        // Android brings a killed app's service back, but nothing downloads
        // until Cadence is opened again.
        if (!starting) finish()
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        synchronized(Companion) {
            if (intent?.action == ACTION_CANCEL) {
                // Only while something downloads; a late tap mustn't cancel the next ones.
                if (instance != null && current != null) cancelAsked = true
                // Not while a start is on its way: that has to reach startForeground.
                if (instance == null && !starting) stopSelf(startId)
                return START_NOT_STICKY
            }
            starting = false
            instance = this
            // Android ends the app unless this comes first, even when the
            // downloads were done before the service got going.
            try {
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
                    startForeground(PROGRESS_ID, progress(this, current ?: DownloadArgs()), ServiceInfo.FOREGROUND_SERVICE_TYPE_DATA_SYNC)
                } else {
                    startForeground(PROGRESS_ID, progress(this, current ?: DownloadArgs()))
                }
            } catch (e: Exception) {
                // Not allowed right now (Cadence was in the background, or the
                // daily allowance is used up); the download still goes on for
                // as long as Android keeps Cadence. Not tried again until it's done.
                refused = true
                finish()
                return START_NOT_STICKY
            }
            if (current == null) finish()
        }
        return START_NOT_STICKY
    }

    /** Android 15 and newer allow a few hours a day of this; then it has to stop. */
    override fun onTimeout(startId: Int, fgsType: Int) {
        synchronized(Companion) {
            refused = true
            finish()
        }
    }

    override fun onDestroy() {
        synchronized(Companion) {
            if (instance === this) instance = null
            sleep()
        }
        super.onDestroy()
    }

    private fun finish() {
        if (instance === this) instance = null
        ServiceCompat.stopForeground(this, ServiceCompat.STOP_FOREGROUND_REMOVE)
        stopSelf()
    }

    companion object {
        private const val CHANNEL = "downloads"
        private const val PROGRESS_ID = 7301
        private const val DONE_ID = 7302
        private const val ACTION_CANCEL = "dev.cadence.android.CANCEL_DOWNLOADS"

        /** The running service, once it's in the foreground. */
        private var instance: DownloadService? = null

        /** Asked to start, and not there yet. */
        private var starting = false

        /** Android refused to let it run this time. */
        private var refused = false

        private var cancelAsked = false

        /** Keeps the processor on with the screen off. */
        private var wakeLock: PowerManager.WakeLock? = null

        /** What's downloading; null once it's done. */
        private var current: DownloadArgs? = null

        /**
         * Shows how the downloads are going, or with no `title`, that they're
         * done. Returns true once after Cancel was tapped.
         */
        @Synchronized
        fun update(context: Context, args: DownloadArgs): Boolean {
            val app = context.applicationContext
            val before = current
            if (args.title == null) {
                current = null
                cancelAsked = false
                refused = false
                sleep()
                // A service still starting stops itself once it's up (onStartCommand).
                instance?.finish()
                if (before != null && (args.finished > 0 || args.failed > 0)) post(app, DONE_ID, done(app, args))
                return false
            }
            current = args
            // While paused there's nothing to stay awake for.
            if (args.paused) sleep() else stayAwake(app)
            val service = instance
            if (service != null) {
                if (before == null || !same(before, args)) post(app, PROGRESS_ID, progress(app, args))
            } else if (!starting && !refused) {
                starting = true
                try {
                    ContextCompat.startForegroundService(app, Intent(app, DownloadService::class.java))
                } catch (e: Exception) {
                    starting = false
                    refused = true
                }
            }
            val cancel = cancelAsked
            cancelAsked = false
            return cancel
        }

        /** Cadence is on screen again, when Android lets the service start: try again if it was refused. */
        @Synchronized
        fun allowAgain() {
            refused = false
        }

        /** Runs out by itself if the updates stop coming. */
        private fun stayAwake(context: Context) {
            val lock = wakeLock ?: context.getSystemService(PowerManager::class.java)
                .newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "cadence:downloads")
                .apply { setReferenceCounted(false) }
                .also { wakeLock = it }
            lock.acquire(60_000)
        }

        private fun sleep() {
            wakeLock?.let { if (it.isHeld) it.release() }
        }

        private fun same(a: DownloadArgs, b: DownloadArgs) =
            a.title == b.title && a.percent == b.percent && a.waiting == b.waiting && a.paused == b.paused

        private fun post(context: Context, id: Int, notification: Notification) {
            try {
                NotificationManagerCompat.from(context).notify(id, notification)
            } catch (e: SecurityException) {
                // Notifications are off; the downloads go on anyway.
            }
        }

        private fun channel(context: Context) {
            val manager = context.getSystemService(NotificationManager::class.java)
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O && manager.getNotificationChannel(CHANNEL) == null) {
                manager.createNotificationChannel(NotificationChannel(CHANNEL, "Downloads", NotificationManager.IMPORTANCE_LOW).apply {
                    description = "How downloads for offline listening are going"
                })
            }
        }

        /** Tapping a notification opens Cadence. */
        private fun openApp(context: Context): PendingIntent? {
            val intent = context.packageManager.getLaunchIntentForPackage(context.packageName) ?: return null
            return PendingIntent.getActivity(context, 0, intent, PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT)
        }

        private fun progress(context: Context, args: DownloadArgs): Notification {
            channel(context)
            val cancel = PendingIntent.getService(
                context,
                1,
                Intent(context, DownloadService::class.java).setAction(ACTION_CANCEL),
                PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT,
            )
            val text = if (args.paused) {
                if (args.waiting == 1) "1 download carries on by itself" else "${args.waiting} downloads carry on by themselves"
            } else {
                listOfNotNull(
                    if (args.percent >= 0) "${args.percent}%" else "Starting…",
                    if (args.waiting > 0) "${args.waiting} more waiting" else null,
                ).joinToString(" · ")
            }
            return NotificationCompat.Builder(context, CHANNEL)
                .setSmallIcon(R.drawable.ic_stat_cadence)
                .setContentTitle(args.title ?: "Downloading")
                .setContentText(text)
                .setProgress(if (args.paused) 0 else 100, args.percent.coerceIn(0, 100), args.percent < 0 && !args.paused)
                .setOngoing(true)
                .setOnlyAlertOnce(true)
                .setSilent(true)
                .setContentIntent(openApp(context))
                .addAction(0, "Cancel", cancel)
                .setForegroundServiceBehavior(NotificationCompat.FOREGROUND_SERVICE_IMMEDIATE)
                .build()
        }

        private fun done(context: Context, args: DownloadArgs): Notification {
            channel(context)
            // Songs or episodes.
            val title = when (args.finished) {
                0 -> "Downloads stopped"
                1 -> "1 download finished"
                else -> "${args.finished} downloads finished"
            }
            val text = if (args.failed > 0) "${args.failed} couldn't be downloaded" else "Ready to play offline"
            return NotificationCompat.Builder(context, CHANNEL)
                .setSmallIcon(R.drawable.ic_stat_cadence)
                .setContentTitle(title)
                .setContentText(text)
                .setContentIntent(openApp(context))
                .setAutoCancel(true)
                .build()
        }
    }
}
