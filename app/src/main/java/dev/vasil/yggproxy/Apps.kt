package dev.vasil.yggproxy

import android.app.Activity
import android.app.AlertDialog
import android.widget.Toast

/**
 * Split tunneling: the apps whose traffic goes around the VPN. The same list in the simple screen
 * and in the full app, so the choice made in one is seen in the other.
 */
object Apps {
    /** The apps to keep out of the VPN; [onDone] gets how many are chosen. */
    fun pick(activity: Activity, onDone: (Int) -> Unit = {}) {
        val prefs = Prefs(activity)
        toast(activity, tr("Загружаю список приложений…"))
        Thread {
            val pm = activity.packageManager
            val excluded = prefs.excludedAppList().toSet()
            val apps = pm.getInstalledApplications(0)
                .filter { it.packageName != activity.packageName && (it.flags and android.content.pm.ApplicationInfo.FLAG_SYSTEM == 0 || pm.getLaunchIntentForPackage(it.packageName) != null) }
                .map { it.packageName to (pm.getApplicationLabel(it).toString()) }
                .sortedWith(compareBy({ it.first !in excluded }, { it.second.lowercase() }))
            activity.runOnUiThread {
                val checked = BooleanArray(apps.size) { apps[it].first in excluded }
                AlertDialog.Builder(activity)
                    .setTitle(tr("Не пускать в VPN"))
                    .setMultiChoiceItems(apps.map { "${it.second}\n${it.first}" }.toTypedArray(), checked) { _, w, on -> checked[w] = on }
                    .setPositiveButton(tr("Сохранить")) { _, _ ->
                        prefs.excludedApps = apps.filterIndexed { i, _ -> checked[i] }.joinToString(",") { it.first }
                        if (prefs.vpnEnabled) YggService.send(activity, YggService.ACTION_RECONCILE)
                        val n = prefs.excludedAppList().size
                        onDone(n)
                        toast(activity, tr("Сохранено: %1\$s", n))
                    }
                    .setNegativeButton(tr("Отмена"), null)
                    .show()
            }
        }.apply { isDaemon = true; start() }
    }

    private fun toast(activity: Activity, s: String) = Toast.makeText(activity, s, Toast.LENGTH_SHORT).show()
}
