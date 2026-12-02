package dev.nexfy.app

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.Service
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.os.IBinder
import android.util.Log

/**
 * Holds the process in the foreground while the browser covers Nexfy during a
 * sign-in. Without it some phones freeze the backgrounded app, so Spotify's
 * redirect to the loopback listener hangs and the page loads forever.
 */
class LoginService : Service() {
    override fun onBind(intent: Intent?): IBinder? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        val manager = getSystemService(NotificationManager::class.java)
        manager.createNotificationChannel(NotificationChannel(CHANNEL, "Login", NotificationManager.IMPORTANCE_LOW))
        val notification = Notification.Builder(this, CHANNEL)
            .setSmallIcon(R.drawable.ic_launcher_monochrome)
            .setContentTitle("Aguardando o login do Spotify")
            .setOngoing(true)
            .build()
        startForeground(ID, notification, ServiceInfo.FOREGROUND_SERVICE_TYPE_DATA_SYNC)
        // The sign-ins it was started for may all have ended before it got here.
        val done = synchronized(lock) {
            starting = (starting - 1).coerceAtLeast(0)
            holders == 0 && starting == 0
        }
        if (done) stopSelf()
        return START_NOT_STICKY
    }

    companion object {
        private const val CHANNEL = "login"
        private const val ID = 7

        private val lock = Any()

        /** Sign-ins running under the service. */
        private var holders = 0

        /** Starts asked for that have not reached [startForeground] yet. */
        private var starting = 0

        /**
         * Run [block] with the process kept awake. Several can overlap (a
         * sign-in tried again while the first still waits): the service ends
         * with the last. It is never stopped before it has gone to the
         * foreground, which Android punishes by killing the app ("did not then
         * call startForeground"); a sign-in that fails at once leaves the
         * stopping to the service itself.
         */
        suspend fun <T> during(context: Context, block: suspend () -> T): T {
            val intent = Intent(context, LoginService::class.java)
            synchronized(lock) {
                holders++
                starting++
            }
            try {
                context.startForegroundService(intent)
            } catch (e: Exception) {
                // Not allowed from where the app is now: the sign-in still runs, unheld.
                synchronized(lock) { starting-- }
                Log.d("Nexfy", "login service: ${e.message}")
            }
            try {
                return block()
            } finally {
                val stop = synchronized(lock) {
                    holders--
                    holders == 0 && starting == 0
                }
                if (stop) context.stopService(intent)
            }
        }
    }
}
