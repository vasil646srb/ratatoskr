package dev.vasil.yggproxy

import android.app.Activity
import android.content.Intent
import android.graphics.Color
import android.graphics.Typeface
import android.net.VpnService
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.view.Gravity
import android.view.View
import android.view.ViewGroup.LayoutParams.MATCH_PARENT
import android.view.ViewGroup.LayoutParams.WRAP_CONTENT
import android.view.WindowInsets
import android.widget.Button
import android.widget.CheckBox
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.TextView
import android.widget.Toast
import java.io.File

/**
 * Simple mode: one button. Connecting walks through every stage on its own and says what it is
 * doing: the Yggdrasil network, the best peer, the trackers' server list, ping to every server,
 * a short speed test of the best ones, the VPN, the best peer towards the chosen server, and a
 * final internet check. With a key for a server the search is skipped: that server and its own
 * peer. Everything else is in the full app («Расширенный режим»).
 */
class SimpleActivity : Activity() {

    private lateinit var prefs: Prefs
    private val ui = Handler(Looper.getMainLooper())
    private lateinit var tvState: TextView
    private lateinit var btn: Button
    private lateinit var stepsBox: LinearLayout
    private lateinit var scroll: ScrollView

    @Volatile private var flow: Thread? = null
    /** Number of the current connection attempt; a cancelled attempt's thread sees a newer one. */
    @Volatile private var gen = 0
    /** The attempt this thread works for (set when the thread starts). */
    private val myGen = ThreadLocal<Int>()
    /** False on a cancelled attempt's thread: it must not touch the screen or the settings. */
    private fun alive() = myGen.get() == null || myGen.get() == gen

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        prefs = Prefs(this)
        I18n.init(this)
        if (prefs.advancedMode) {
            openAdvanced()
            return
        }
        // The screen between the system bars; the bars themselves keep the app's colour.
        val root = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setBackgroundColor(ACCENT)
        }
        val screen = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setBackgroundColor(Color.parseColor("#F4F6F4"))
            setPadding(dp(20), dp(12), dp(20), dp(12))
        }
        root.addView(screen, LinearLayout.LayoutParams(MATCH_PARENT, MATCH_PARENT))
        // Top bar: the name and the way into the full app.
        val top = LinearLayout(this).apply { orientation = LinearLayout.HORIZONTAL; gravity = Gravity.CENTER_VERTICAL }
        top.addView(TextView(this).apply {
            text = "Ratatoskr"; textSize = 26f; setTypeface(typeface, Typeface.BOLD); setTextColor(ACCENT)
        }, LinearLayout.LayoutParams(0, WRAP_CONTENT, 1f))
        top.addView(Button(this, null, android.R.attr.borderlessButtonStyle).apply {
            text = tr("Эксперт ›"); isAllCaps = false; textSize = 15f; setTextColor(ACCENT)
            setOnClickListener {
                prefs.advancedMode = true
                openAdvanced()
            }
        })
        screen.addView(top)
        screen.addView(TextView(this).apply {
            text = tr("Интернет через Yggdrasil"); textSize = 14f; setTextColor(Color.DKGRAY); setPadding(0, 0, 0, dp(16))
        })
        tvState = TextView(this).apply { textSize = 17f; setTextColor(Color.BLACK); setPadding(0, 0, 0, dp(12)) }
        screen.addView(tvState)
        btn = Button(this).apply {
            isAllCaps = false; textSize = 20f; setTextColor(Color.WHITE)
            setBackgroundColor(ACCENT)
            setOnClickListener { onButton() }
        }
        screen.addView(btn, LinearLayout.LayoutParams(MATCH_PARENT, dp(64)))
        screen.addView(buildDash())
        stepsBox = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL; setPadding(0, dp(16), 0, dp(16)) }
        scroll = ScrollView(this).apply { addView(stepsBox) }
        screen.addView(scroll, LinearLayout.LayoutParams(MATCH_PARENT, 0, 1f))
        // Below: the servers and keys, and the settings.
        val bottom = LinearLayout(this).apply { orientation = LinearLayout.HORIZONTAL; gravity = Gravity.CENTER_VERTICAL }
        bottom.addView(Button(this, null, android.R.attr.borderlessButtonStyle).apply {
            text = tr("Серверы и ключи"); isAllCaps = false; textSize = 15f; setTextColor(ACCENT)
            setOnClickListener { serversScreen() }
        }, LinearLayout.LayoutParams(0, WRAP_CONTENT, 1f))
        bottom.addView(Button(this, null, android.R.attr.borderlessButtonStyle).apply {
            text = tr("Настройки"); isAllCaps = false; textSize = 15f; setTextColor(ACCENT)
            setOnClickListener { settingsScreen() }
        }, LinearLayout.LayoutParams(0, WRAP_CONTENT, 1f))
        screen.addView(bottom)
        setContentView(root)
        fitSystemBars(root)
        render()
        // Android 13+: without this the owner's answer to a request (and chat messages) would
        // arrive silently — the simple mode never asked before.
        if (Build.VERSION.SDK_INT >= 33 && checkSelfPermission(android.Manifest.permission.POST_NOTIFICATIONS) != android.content.pm.PackageManager.PERMISSION_GRANTED) {
            requestPermissions(arrayOf(android.Manifest.permission.POST_NOTIFICATIONS), 1)
        }
        intent?.getStringExtra(YggService.EXTRA_CHAT)?.let { openChat(it) }
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        setIntent(intent)
        intent.getStringExtra(YggService.EXTRA_CHAT)?.let { openChat(it) }
    }

    /**
     * Edge-to-edge (forced on Android 15+): the buttons at the bottom must not fall under the
     * system navigation bar, and the name at the top — under the status bar. The root is padded
     * by the bars, so the buttons stand clear of them; the app's colour shows behind them.
     */
    private fun fitSystemBars(root: View) {
        if (Build.VERSION.SDK_INT < 30) {
            @Suppress("DEPRECATION")
            window.statusBarColor = ACCENT
            @Suppress("DEPRECATION")
            window.navigationBarColor = ACCENT
            return
        }
        window.setDecorFitsSystemWindows(false)
        window.isNavigationBarContrastEnforced = false // no light scrim over the app's colour
        root.setOnApplyWindowInsetsListener { v, ins ->
            val bars = ins.getInsets(WindowInsets.Type.systemBars() or WindowInsets.Type.displayCutout())
            val ime = ins.getInsets(WindowInsets.Type.ime())
            v.setPadding(bars.left, bars.top, bars.right, maxOf(bars.bottom, ime.bottom))
            WindowInsets.CONSUMED
        }
    }

    /** Chat with [server]'s owner (any server we have access to or asked for it). */
    private fun openChat(server: String) {
        Chat.open(this, tr("Чат: %1\$s", prefs.label(server)),
            tr("Напишите владельцу сервера — ответ придёт сюда и уведомлением."), mineIsOwner = false,
            load = { Chat.sync(server, it) }, send = { Chat.send(server, it) },
            seen = { prefs.setChatSeen(server, it); prefs.setChatNotified(server, maxOf(it, prefs.chatNotified(server))) })
    }

    /**
     * The settings of the simple screen: the usual ones (which apps go around the VPN, the
     * language, the node in the background) and a way into the full app, where the rest of them
     * is. Split tunneling lives here, not in the full app only (issue #3).
     */
    private fun settingsScreen() {
        val list = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL; setPadding(dp(16), dp(4), dp(16), dp(8)) }
        fun head(t: String) = list.addView(TextView(this).apply {
            text = t; textSize = 13f; setTextColor(Color.GRAY); setPadding(0, dp(12), 0, dp(2))
        })
        fun item(t: String, f: () -> Unit) = list.addView(Button(this, null, android.R.attr.borderlessButtonStyle).apply {
            text = t; isAllCaps = false; textSize = 15f; setTextColor(ACCENT); gravity = Gravity.START
            setOnClickListener { f() }
        }, LinearLayout.LayoutParams(MATCH_PARENT, WRAP_CONTENT))

        head(tr("Простые настройки"))
        // Split tunneling: the same list as in the full app.
        val appsBtn = Button(this, null, android.R.attr.borderlessButtonStyle).apply {
            text = tr("Приложения без VPN (%1\$s)", prefs.excludedAppList().size)
            isAllCaps = false; textSize = 15f; setTextColor(ACCENT); gravity = Gravity.START
        }
        list.addView(appsBtn, LinearLayout.LayoutParams(MATCH_PARENT, WRAP_CONTENT))
        appsBtn.setOnClickListener { Apps.pick(this) { n -> appsBtn.text = tr("Приложения без VPN (%1\$s)", n) } }
        list.addView(TextView(this).apply {
            text = tr("Приложения, которые обходят VPN: их трафик идёт с вашего обычного адреса.")
            textSize = 13f; setTextColor(Color.DKGRAY); setPadding(0, 0, 0, dp(6))
        })
        // Language: the same choice as in the full app.
        list.addView(TextView(this).apply {
            text = "Язык / Language"; textSize = 13f; setTextColor(Color.GRAY); setPadding(0, dp(10), 0, 0)
        })
        list.addView(android.widget.RadioGroup(this).apply {
            orientation = LinearLayout.HORIZONTAL
            listOf("system" to tr("Системный"), "ru" to "Русский", "en" to "English").forEachIndexed { i, (code, name) ->
                addView(android.widget.RadioButton(this@SimpleActivity).apply {
                    id = 9200 + i; text = name; isChecked = prefs.language == code
                    setOnClickListener {
                        if (prefs.language == code) return@setOnClickListener
                        prefs.language = code
                        I18n.apply(code)
                        recreate()
                    }
                })
            }
        })
        list.addView(CheckBox(this).apply {
            text = tr("Работать в фоне: пинговать серверы и корень, когда приложение свёрнуто")
            isChecked = prefs.keepNode; textSize = 14f
            setOnCheckedChangeListener { _, on ->
                prefs.keepNode = on
                if (State.serviceRunning) YggService.send(this@SimpleActivity, YggService.ACTION_RECONCILE)
            }
        })
        head(tr("Экспертные настройки"))
        item(tr("Полное приложение (Эксперт) ›")) {
            prefs.advancedMode = true
            openAdvanced()
        }
        android.app.AlertDialog.Builder(this)
            .setTitle(tr("Настройки"))
            .setView(ScrollView(this).apply { addView(list) })
            .setNegativeButton(tr("Закрыть"), null)
            .show()
    }

    /**
     * Known exit servers at once (saved and from the trackers), each with what we may do there:
     * connect (our key or public), ask the owner for access, or wait for the answer. The access
     * is checked without sending any request; a request goes only from its button.
     */
    private fun serversScreen() {
        val list = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL; setPadding(dp(16), dp(4), dp(16), dp(8)) }
        val head = LinearLayout(this).apply { orientation = LinearLayout.HORIZONTAL }
        val status = TextView(this).apply { textSize = 13f; setTextColor(Color.DKGRAY); setPadding(0, dp(4), 0, dp(8)) }
        list.addView(head)
        list.addView(status)
        val rows = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL }
        list.addView(rows)
        val d = android.app.AlertDialog.Builder(this).setTitle(tr("Серверы и ключи"))
            .setView(ScrollView(this).apply { addView(list) })
            .setNegativeButton(tr("Закрыть"), null).show()
        fun headButton(t: String, f: () -> Unit) = head.addView(Button(this, null, android.R.attr.borderlessButtonStyle).apply {
            text = t; isAllCaps = false; textSize = 14f; setTextColor(ACCENT)
            setOnClickListener { d.dismiss(); f() }
        }, LinearLayout.LayoutParams(0, WRAP_CONTENT, 1f))
        headButton(tr("Сканировать QR")) {
            @Suppress("DEPRECATION")
            startActivityForResult(Intent(this, ScanActivity::class.java), REQ_SCAN)
        }
        headButton(tr("Ввести ключ")) { keyDialog() }

        /** One row: the server, its ping and status, and the button for what can be done. */
        fun row(addr: String, ping: Long?, code: String?, expires: Long) {
            val tag = "srv:$addr"
            val box = rows.findViewWithTag<LinearLayout>(tag) ?: LinearLayout(this).apply {
                this.tag = tag; orientation = LinearLayout.HORIZONTAL; gravity = Gravity.CENTER_VERTICAL
                setPadding(0, dp(6), 0, dp(6)); rows.addView(this)
            }
            box.removeAllViews()
            val public = addr in State.trackerPublic
            val mark = when { code == "ok" && prefs.keyFor(addr) == null && public -> "🌐"; code == "ok" -> "🔑"; else -> "🔒" }
            val what = when {
                code == null -> tr("проверяю доступ…")
                code == "ok" && expires > 0 -> tr("доступ есть") + Ygg.keyLeft(expires)
                code == "ok" -> if (public) tr("публичный") else tr("доступ есть")
                code == "closed" -> tr("закрыт")
                code == "pending" -> tr("запрос отправлен, ждёт ответа")
                code.startsWith("error") -> tr("нет связи")
                else -> Ygg.accessText(code)
            }
            box.addView(TextView(this).apply {
                val name = prefs.serverNameOf(addr)
                text = "$mark ${name ?: addr}\n${if (name != null) "$addr\n" else ""}${ping?.let { tr("%1\$s мс · ", it) } ?: ""}$what"
                textSize = 13f; typeface = Typeface.MONOSPACE
                setTextColor(when (code) { "ok" -> ACCENT; "denied", "bad_key", "other_device" -> Color.parseColor("#B03020"); else -> Color.DKGRAY })
            }, LinearLayout.LayoutParams(0, WRAP_CONTENT, 1f))
            fun action(t: String, enabled: Boolean = true, f: () -> Unit = {}) = box.addView(Button(this).apply {
                text = t; isAllCaps = false; textSize = 13f; isEnabled = enabled
                setOnClickListener { f() }
            })
            when (code) {
                "ok" -> action(tr("Подключиться")) {
                    d.dismiss()
                    if (VpnService.prepare(this) != null || flow != null) { prefs.server = addr; toast(tr("Сервер выбран — нажмите «Подключиться»")) }
                    else startFlow { switchFlow(addr) }
                }
                "closed", "expired" -> action(if (code == "expired") tr("Продлить") else tr("Запросить доступ")) {
                    messageDialog(addr) { c -> row(addr, ping, c, 0) }
                }
                // While the owner decides: a word to them, if the server takes chat messages.
                "pending" -> if (addr in State.chatServers) action(tr("Написать")) { openChat(addr) } else action(tr("Ждёт ответа"), enabled = false)
                "denied" -> action(tr("Отклонён"), enabled = false)
                else -> {}
            }
        }

        val known = (prefs.serverList() + State.trackerExits.map { it.first }).distinct()
        known.forEach { row(it, null, State.requests[it].takeIf { c -> c == "pending" || c == "denied" }, 0) }
        status.text = if (known.isEmpty()) tr("Загружаю список серверов от трекеров…") else tr("Серверов: %1\$s. Доступ проверяется без отправки запросов.", known.size)
        Thread {
            var all = known
            if (State.trackerExits.isEmpty() && State.nodeRunning) {
                val exits = LinkedHashMap<String, Long>()
                val public = HashSet<String>()
                for (t in prefs.trackerList()) {
                    val v = Ygg.fetchTracker(t, "/exits") ?: continue
                    Ygg.parseExits(v, exits, public)
                    if (exits.isNotEmpty()) break
                }
                if (exits.isNotEmpty()) {
                    State.trackerExits = exits.map { it.key to it.value }
                    State.trackerPublic = public
                    Ygg.writeMonitors(filesDir, prefs)
                }
                all = (prefs.serverList() + exits.keys).distinct()
                ui.post {
                    all.forEach { row(it, exits[it]?.takeIf { p -> p >= 0 }, null, 0) }
                    status.text = if (all.isEmpty()) tr("Серверов не найдено: трекеры не ответили. Можно ввести ключ или отсканировать QR.")
                        else tr("Серверов: %1\$s. Доступ проверяется без отправки запросов.", all.size)
                }
            }
            if (!State.nodeRunning) { ui.post { status.text = tr("Узел Yggdrasil ещё запускается — откройте этот список чуть позже.") }; return@Thread }
            val rtt = Ygg.rttByAddr(Ygg.fetchRtt())
            val trackerPing = State.trackerExits.toMap()
            all.take(20).map { a ->
                Thread {
                    val (code, exp) = Ygg.probeAccess(a, prefs.keyFor(a), ask = false)
                    prefs.noteAccess(a, code, exp)
                    val ping = rtt[a]?.takeIf { !it.isNull("rtt_ms") }?.optLong("rtt_ms") ?: trackerPing[a]?.takeIf { it >= 0 }
                    if (code == "pending" || code == "denied") State.requests[a] = code
                    ui.post { if (d.isShowing) row(a, ping, code, exp) }
                }.apply { isDaemon = true; start() }
            }
        }.apply { isDaemon = true; start() }
    }

    /** A server's key: scan its QR code, or type the address and the key. */
    private fun keyDialog() {
        val box = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL; setPadding(dp(20), dp(8), dp(20), 0) }
        box.addView(TextView(this).apply {
            text = tr("Серверы закрыты: нужен ключ от владельца сервера. Отсканируйте его QR-код или введите адрес и ключ.")
            setTextColor(Color.DKGRAY)
        })
        val etAddr = android.widget.EditText(this).apply { hint = tr("адрес сервера 200:… или ссылка"); textSize = 14f }
        val etKey = android.widget.EditText(this).apply { hint = tr("ключ или пароль доступа"); textSize = 14f }
        box.addView(etAddr); box.addView(etKey)
        android.app.AlertDialog.Builder(this).setTitle(tr("Ключ доступа")).setView(box)
            .setPositiveButton(tr("Сохранить")) { _, _ -> saveKey(etAddr.text.toString(), etKey.text.toString()) }
            .setNeutralButton(tr("Сканировать QR")) { _, _ ->
                @Suppress("DEPRECATION")
                startActivityForResult(Intent(this, ScanActivity::class.java), REQ_SCAN)
            }
            .setNegativeButton(tr("Отмена"), null).show()
    }

    /** The request itself: a message to the owner, sent through the node (no VPN needed). */
    private fun messageDialog(server: String, onDone: (String) -> Unit = {}) {
        val box = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL; setPadding(dp(20), dp(8), dp(20), 0) }
        box.addView(TextView(this).apply {
            text = tr("Владелец сервера увидит название вашего устройства (%1\$s) и сообщение. Когда он одобрит запрос, подключение заработает само.", Ygg.deviceName())
            setTextColor(Color.DKGRAY)
        })
        val et = android.widget.EditText(this).apply {
            hint = tr("сообщение владельцу: кто вы и зачем"); textSize = 14f; minLines = 2
            filters = arrayOf(android.text.InputFilter.LengthFilter(200))
        }
        box.addView(et)
        android.app.AlertDialog.Builder(this).setTitle(server).setView(box)
            .setPositiveButton(tr("Отправить запрос")) { _, _ ->
                val msg = et.text.toString()
                say(tr("Отправляю запрос доступа к %1\$s", server))
                Thread {
                    val (code, exp) = Ygg.probeAccess(server, null, ask = true, message = msg)
                    prefs.noteAccess(server, code, exp)
                    ui.post {
                        prefs.addServer(server)
                        State.requests[server] = code
                        // Followed in the background: a notification when the owner answers.
                        if (code == "pending") prefs.addPending(server)
                        Ygg.writeMonitors(filesDir, prefs)
                        if (code == "pending") finish(tr("отправлен — придёт уведомление, когда владелец ответит"))
                        else finish(Ygg.accessText(code), ok = code == "ok")
                        onDone(code)
                    }
                }.apply { isDaemon = true; start() }
            }
            .setNegativeButton(tr("Отмена"), null).show()
    }

    private fun saveKey(text: String, typedKey: String) {
        val server = Ygg.serverFromText(text) ?: run { toast(tr("Это не адрес сервера Ratatoskr")); return }
        val key = Ygg.keyFromText(text) ?: Ygg.typedKey(typedKey).takeIf { it.isNotEmpty() }
        if (key == null) { toast(tr("Нет ключа: попросите у владельца QR-код или ключ")); return }
        prefs.setKey(server, key)
        prefs.addServer(server)
        prefs.setServerPeers(server, Ygg.peersFromText(text))
        Ygg.writeMonitors(filesDir, prefs)
        say(tr("Ключ для %1\$s сохранён — нажмите «Подключиться»", server), Mark.DONE)
        if (prefs.vpnEnabled && flow == null) startFlow { switchFlow(server) }
    }

    private fun openAdvanced() {
        // A notification's chat request goes along.
        startActivity(Intent(this, MainActivity::class.java).also { i -> intent?.extras?.let { i.putExtras(it) } })
        finish()
    }

    override fun onStart() {
        super.onStart()
        State.uiShown()
        State.stoppedByUser = false
        try { YggService.send(this, YggService.ACTION_RECONCILE) } catch (e: Exception) { State.log("simple", tr("сервис не запустился: %1\$s", e.message)) }
        ui.post(tick)
        Updates.check(this, prefs)
    }

    override fun onDestroy() {
        dashExec.shutdownNow()
        super.onDestroy()
    }

    override fun onStop() {
        super.onStop()
        ui.removeCallbacks(tick)
        State.uiHidden()
        YggService.instance?.requestReconcile()
    }

    private val tick = object : Runnable {
        override fun run() {
            if (flow == null) render()
            ui.postDelayed(this, 1000)
        }
    }

    // ------------------------------------------------------------------------------- connected panel

    private lateinit var dash: LinearLayout
    private lateinit var tvNet: TextView
    private lateinit var tvExit: TextView
    private lateinit var tvPing: TextView
    private lateinit var tvNow: TextView
    private lateinit var tvAvg: TextView
    private lateinit var tvTotal: TextView
    private lateinit var tvSpeed: TextView
    @Volatile private var speedRunning = false

    /** Fresh node data for the panel, polled off the UI thread once a second. */
    @Volatile private var dPeers = -1
    @Volatile private var dRootOk = false
    @Volatile private var dRtt: Long? = null
    @Volatile private var dAvg: Long? = null
    @Volatile private var dExitMs: Long? = null
    @Volatile private var dExitAt = 0L
    @Volatile private var dRttMap: Map<String, org.json.JSONObject> = emptyMap()
    private val dashExec = java.util.concurrent.Executors.newSingleThreadExecutor()
    private val dashBusy = java.util.concurrent.atomic.AtomicBoolean(false)
    /** Tunnel byte counters, one sample a second: (time ms, rx, tx). */
    private val samples = ArrayDeque<LongArray>()

    private fun buildDash(): LinearLayout {
        fun line(size: Float, bold: Boolean = false) = TextView(this).apply {
            textSize = size; setTextColor(Color.BLACK); setPadding(0, dp(5), 0, dp(1))
            if (bold) setTypeface(typeface, Typeface.BOLD)
        }
        dash = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL; setPadding(0, dp(18), 0, 0); visibility = android.view.View.GONE }
        tvNet = line(15f).also { dash.addView(it) }
        tvExit = line(15f).also { dash.addView(it) }
        tvPing = line(22f, true).also { dash.addView(it) }
        tvNow = line(17f).also { dash.addView(it) }
        tvAvg = line(15f).also { dash.addView(it) }
        tvTotal = line(13.5f).also { it.setTextColor(Color.DKGRAY); dash.addView(it) }
        tvSpeed = line(15f).also { dash.addView(it) }
        val buttons = LinearLayout(this).apply { orientation = LinearLayout.HORIZONTAL }
        buttons.addView(Button(this).apply {
            text = tr("Сменить сервер"); isAllCaps = false; textSize = 16f
            setOnClickListener { chooseServer() }
        }, LinearLayout.LayoutParams(0, WRAP_CONTENT, 1f))
        buttons.addView(Button(this).apply {
            text = tr("Тест скорости"); isAllCaps = false; textSize = 16f
            setOnClickListener { speedTest() }
        }, LinearLayout.LayoutParams(0, WRAP_CONTENT, 1f))
        dash.addView(buttons, LinearLayout.LayoutParams(MATCH_PARENT, WRAP_CONTENT).apply { topMargin = dp(18) })
        dash.addView(Button(this).apply {
            text = tr("Чат с сервером"); isAllCaps = false; textSize = 16f
            setOnClickListener { Ygg.serverFromText(prefs.server)?.let { openChat(it) } ?: toast(tr("Сервер не выбран")) }
        }, LinearLayout.LayoutParams(MATCH_PARENT, WRAP_CONTENT))
        return dash
    }

    private fun pollDash() {
        if (!dashBusy.compareAndSet(false, true)) return
        dashExec.execute {
            try {
                val st = Ygg.fetchStats()?.optJSONObject("node")
                dRootOk = st != null && st.optString("root") != st.optString("public_key")
                dPeers = Ygg.fetchPeers()?.optJSONArray("peers")?.length() ?: if (st == null) -1 else 0
                val byAddr = Ygg.rttByAddr(Ygg.fetchRtt())
                dRttMap = byAddr
                val cur = byAddr.values.firstOrNull { it.optBoolean("connected") }
                dRtt = cur?.takeIf { !it.isNull("rtt_ms") }?.optLong("rtt_ms")
                dAvg = cur?.takeIf { !it.isNull("avg_ms") }?.optLong("avg_ms")
                // The exit itself answers through the tunnel: checked every 10 s.
                if (System.currentTimeMillis() - dExitAt > 10_000) {
                    dExitMs = Ygg.probeExit()
                    dExitAt = System.currentTimeMillis()
                }
            } finally { dashBusy.set(false) }
        }
    }

    private fun mbit(bytesPerSec: Double) = when {
        bytesPerSec * 8 >= 1_000_000 -> tr("%.1f Мбит/с").format(bytesPerSec * 8 / 1_000_000)
        else -> tr("%.0f кбит/с").format(bytesPerSec * 8 / 1000)
    }

    /** The panel shown while connected (instead of the steps). */
    private fun renderDash() {
        pollDash()
        val now = System.currentTimeMillis()
        samples.addLast(longArrayOf(now, State.tunRx, State.tunTx))
        while (samples.size > 61) samples.removeFirst()
        fun rate(back: Int): Pair<Double, Double>? {
            if (samples.size < 2) return null
            val a = samples[maxOf(0, samples.size - 1 - back)]
            val b = samples.last()
            val dt = (b[0] - a[0]) / 1000.0
            if (dt <= 0) return null
            return maxOf(0.0, (b[1] - a[1]) / dt) to maxOf(0.0, (b[2] - a[2]) / dt)
        }
        val peers = dPeers
        tvNet.text = tr("Сеть Yggdrasil: ") + when {
            peers < 0 -> tr("узел не отвечает ✖")
            peers == 0 -> tr("нет пиров ✖")
            !dRootOk -> tr("пиров %1\$s, ищу сеть…", peers)
            else -> tr("подключено ✔ · пиров %1\$s", peers)
        }
        val acc = State.access?.takeIf { it.first == Ygg.serverFromText(prefs.server) }
        val srv = Ygg.serverFromText(prefs.server)
        val srvName = srv?.let { prefs.serverNameOf(it) }
        tvExit.text = tr("Сервер выхода: ") + (srvName?.let { "$it\n${prefs.server}" } ?: prefs.server) + "\n" + when {
            dExitAt == 0L -> tr("проверяю…")
            dExitMs != null -> tr("на связи ✔ (ответ %1\$s мс)", dExitMs)
            else -> tr("не отвечает ✖")
        } + (acc?.let { Ygg.keyLeft(it.third) } ?: "") + "\n" + Ygg.modeText().replaceFirstChar { it.uppercase() }
        tvPing.text = tr("Пинг: ") + (dRtt?.let { tr("%1\$s мс", it) } ?: "—") + (dAvg?.let { tr("  (средний %1\$s мс)", it) } ?: "")
        val n = rate(1)
        tvNow.text = tr("Сейчас: ") + (n?.let { "↓ ${mbit(it.first)}   ↑ ${mbit(it.second)}" } ?: "—")
        val m = rate(60)
        tvAvg.text = tr("В среднем за минуту: ") + (m?.let { "↓ ${mbit(it.first)}   ↑ ${mbit(it.second)}" } ?: "—")
        tvTotal.text = tr("Передано: ↓ %1\$s   ↑ %2\$s", Ygg.human(State.tunRx), Ygg.human(State.tunTx))
    }

    /** Speed to the exit server: 8 s download, then 8 s upload, shown as it goes. */
    private fun speedTest() {
        if (speedRunning) return
        speedRunning = true
        Thread {
            val done = mutableListOf<String>()
            fun show(extra: String?) = ui.post { tvSpeed.text = tr("Скорость до сервера:\n") + (done + listOfNotNull(extra)).joinToString("\n") }
            for (download in listOf(true, false)) {
                val dir = if (download) tr("↓ приём") else tr("↑ отдача")
                show("$dir: …")
                done += Ygg.speedTest(download, 8) { show(tr("%1\$s: %%.1f Мбит/с …", dir).format(it)) }
                show(null)
            }
            speedRunning = false
        }.apply { isDaemon = true; start() }
    }

    /** «Сменить сервер»: automatic (best ping) or one from the list, with the node's ping. */
    private fun chooseServer() {
        val cur = Ygg.serverFromText(prefs.server)
        val ping = HashMap<String, Long>()
        for ((addr, o) in dRttMap) if (!o.isNull("avg_ms")) ping[addr] = o.optLong("avg_ms")
        val all = (State.trackerExits.map { it.first } + prefs.serverList()).mapNotNull { Ygg.serverFromText(it) }.distinct()
        val others = all.filter { it != cur }.sortedWith(compareBy({ prefs.ckrWanted && it !in State.ckrServers }, { ping[it] ?: Long.MAX_VALUE }))
        if (others.isEmpty()) { toast(tr("Других серверов пока нет")); return }
        val labels = listOf(tr("Автоматически: лучший по пингу")) + others.map { s ->
            (if (prefs.isOwn(s)) "🔑 " else if (s in State.trackerPublic) "🌐 " else "🔒 ") + prefs.label(s) + "  —  " + (ping[s]?.let { tr("%1\$s мс", it) } ?: tr("нет ответа")) +
                (if (s in State.ckrServers) "  · CKR" else "")
        }
        android.app.AlertDialog.Builder(this)
            .setTitle(tr("Сменить сервер"))
            .setItems(labels.toTypedArray()) { _, i ->
                val usable = others.filter { prefs.isOwn(it) || it in State.trackerPublic }
                val target = if (i == 0) usable.firstOrNull { ping.containsKey(it) } ?: usable.firstOrNull() ?: run { toast(tr("Нет других серверов с доступом")); return@setItems }
                    else others[i - 1]
                startFlow { switchFlow(target) }
            }
            .setNegativeButton(tr("Отмена"), null)
            .show()
    }

    /** Switch the exit without touching the node (it keeps its peers and paths). */
    private fun switchFlow(server: String) {
        headline(tr("Переключаю сервер…"))
        say(tr("Переключаю на %1\$s", server))
        say(tr("Проверяю доступ"))
        val (acc, accExp) = Ygg.probeAccess(server, prefs.keyFor(server), ask = false)
        prefs.noteAccess(server, acc, accExp)
        if (acc != "ok") throw Stop("$server: ${Ygg.accessText(acc)}")
        finish(tr("доступ есть"))
        if (!useServer(server)) throw Stop(tr("VPN к серверу %1\$s не поднялся", server))
        waitFor(45) { Ygg.probeExit() } ?: throw Stop(tr("сервер %1\$s не отвечает через туннель", server))
        finish(tr("на связи"))
        say(tr("Проверяю выход в интернет"))
        val net = Ygg.checkInternet()
        if (!net.startsWith("OK")) throw Stop(tr("интернет через сервер не открывается: %1\$s", net))
        finish(tr("работает"))
        connectedNow()
    }

    /** Connected: the steps go, the panel takes their place. */
    private fun connectedNow() {
        dExitAt = 0L
        samples.clear()
        ui.post { stepsBox.removeAllViews(); current = null }
    }

    /** Button and headline when no connection is being set up. */
    private fun render() {
        if (!::btn.isInitialized) return
        val busy = flow != null
        btn.text = when {
            busy -> tr("Отменить")
            prefs.vpnEnabled -> tr("Отключиться")
            else -> tr("Подключиться")
        }
        val connected = !busy && prefs.vpnEnabled && State.vpnActive
        dash.visibility = if (connected) android.view.View.VISIBLE else android.view.View.GONE
        scroll.visibility = if (connected && stepsBox.childCount == 0) android.view.View.GONE else android.view.View.VISIBLE
        if (busy) return
        if (connected) renderDash()
        tvState.text = when {
            prefs.vpnEnabled && State.vpnActive -> tr("Подключено ✔")
            prefs.vpnEnabled -> tr("VPN включается…")
            !State.nodeRunning -> tr("Не подключено")
            else -> tr("Не подключено · узел Yggdrasil работает")
        }
    }

    private fun onButton() {
        when {
            flow != null -> cancelFlow()
            prefs.vpnEnabled -> {
                prefs.vpnEnabled = false
                YggService.send(this, YggService.ACTION_RECONCILE)
                stepsBox.removeAllViews()
                say(tr("VPN отключён"), Mark.DONE)
                render()
            }
            else -> {
                val i = VpnService.prepare(this)
                @Suppress("DEPRECATION")
                if (i != null) startActivityForResult(i, REQ_VPN) else startFlow()
            }
        }
    }

    @Deprecated("Activity API")
    override fun onActivityResult(requestCode: Int, resultCode: Int, data: Intent?) {
        @Suppress("DEPRECATION")
        super.onActivityResult(requestCode, resultCode, data)
        if (requestCode == REQ_VPN) {
            if (resultCode == RESULT_OK) startFlow() else toast(tr("Без разрешения на VPN подключиться нельзя"))
        }
        if (requestCode == REQ_SCAN && resultCode == RESULT_OK) {
            data?.getStringExtra(ScanActivity.EXTRA_TEXT)?.let { saveKey(it, "") }
        }
    }

    // ------------------------------------------------------------------------------- steps on screen

    private enum class Mark(val sign: String, val color: Int) {
        WORK("…", Color.parseColor("#B07000")),
        DONE("✓", Color.parseColor("#1F6F43")),
        FAIL("✗", Color.parseColor("#B03020")),
        INFO("·", Color.DKGRAY),
    }

    private var current: TextView? = null
    private var currentText = ""

    /**
     * Cancel: back to the start at once — VPN off (the attempt may have turned it on to test
     * servers), steps cleared, «Подключиться». The old thread may still sit in a network call;
     * it is detached and changes nothing any more.
     */
    private fun cancelFlow() {
        val t = flow
        gen++
        flow = null
        t?.interrupt()
        prefs.vpnEnabled = false
        YggService.send(this, YggService.ACTION_RECONCILE)
        stepsBox.removeAllViews()
        current = null
        State.log("simple", tr("подключение отменено"))
        render()
    }

    /** A new step (shown as in progress) or a plain line. Safe from any thread. */
    private fun say(text: String, mark: Mark = Mark.WORK) {
        if (alive()) sayNow(text, mark)
    }

    private fun sayNow(text: String, mark: Mark) = ui.post {
        State.log("simple", text)
        val tv = TextView(this).apply {
            textSize = if (mark == Mark.INFO) 13.5f else 15.5f
            setTextColor(mark.color)
            setPadding(if (mark == Mark.INFO) dp(22) else 0, dp(if (mark == Mark.INFO) 1 else 7), 0, dp(1))
            this.text = "${mark.sign} $text"
        }
        stepsBox.addView(tv)
        if (mark == Mark.WORK) { current = tv; currentText = text } else if (mark != Mark.INFO) current = null
        scroll.post { scroll.fullScroll(ScrollView.FOCUS_DOWN) }
    }

    /** Close the current step: ✓ (or ✗) with a short result. */
    private fun finish(result: String, ok: Boolean = true) {
        if (alive()) finishNow(result, ok)
    }

    private fun finishNow(result: String, ok: Boolean) = ui.post {
        val tv = current ?: return@post
        val m = if (ok) Mark.DONE else Mark.FAIL
        tv.text = "${m.sign} $currentText" + (if (result.isNotEmpty()) " — $result" else "")
        tv.setTextColor(m.color)
        State.log("simple", "$currentText: $result")
        current = null
    }

    private fun headline(t: String) {
        if (alive()) ui.post { tvState.text = t }
    }

    // ------------------------------------------------------------------------------- the connection

    private open class Stop(msg: String) : Exception(msg)
    /** No server we may use: offer an access request. */
    private class NoAccess(msg: String) : Stop(msg)


    private fun startFlow(body: () -> Unit = { connectFlow() }) {
        if (flow != null) return
        stepsBox.removeAllViews()
        current = null
        val g = ++gen
        val t = Thread {
            myGen.set(g)
            try {
                body()
            } catch (e: Stop) {
                finish(e.message ?: "", ok = false)
                say(e.message ?: tr("не удалось"), Mark.FAIL)
                headline(tr("Не подключено"))
                if (e is NoAccess && alive()) ui.post {
                    stepsBox.addView(Button(this).apply {
                        text = tr("Запросить доступ у владельца…"); isAllCaps = false
                        setOnClickListener { serversScreen() }
                    })
                }
            } catch (e: InterruptedException) {
                // cancelled: cancelFlow has already reset the screen
            } catch (e: Exception) {
                finish(tr("ошибка: %1\$s", e.message), ok = false)
                headline(tr("Не подключено"))
            } finally {
                if (alive()) {
                    flow = null
                    ui.post { render() }
                }
            }
        }
        flow = t
        render()
        t.isDaemon = true
        t.start()
    }

    private fun pause(ms: Long) {
        if (!alive()) throw InterruptedException()
        Thread.sleep(ms)
        if (!alive()) throw InterruptedException()
    }

    /** Wait up to [secs] for [f] to give a non-null value, polling every second. */
    private fun <T> waitFor(secs: Int, f: () -> T?): T? {
        repeat(secs) {
            f()?.let { return it }
            pause(1000)
        }
        return f()
    }

    private fun peersList(): List<org.json.JSONObject> {
        val a = Ygg.fetchPeers()?.optJSONArray("peers") ?: return emptyList()
        return (0 until a.length()).map { a.getJSONObject(it) }
    }

    private fun host(p: org.json.JSONObject) = p.optString("uri").substringAfter("://").substringBefore('?').ifEmpty { tr("входящий") }

    private fun connectFlow() {
        headline(tr("Подключаюсь…"))
        // 1. The node.
        say(tr("Запускаю узел Yggdrasil"))
        val stats = waitFor(40) { Ygg.fetchStats() } ?: throw Stop(tr("узел не запустился (см. логи в расширенном режиме)"))
        finish(tr("адрес %1\$s", stats.optJSONObject("node")?.optString("address") ?: "?"))

        // 2. The network.
        say(tr("Жду подключения к сети Yggdrasil"))
        val joined = waitFor(90) {
            val n = Ygg.fetchStats()?.optJSONObject("node") ?: return@waitFor null
            val peers = peersList().size
            if (peers > 0 && n.optString("root") != n.optString("public_key")) peers else null
        } ?: throw Stop(tr("нет связи с сетью: ни один пир не отвечает (проверьте интернет)"))
        finish(tr("пиров на связи: %1\$s", joined))

        // A server we hold a key for: that one (and its own peer), no search among the others.
        if (keyedFlow()) return

        // 3. Peers.
        say(tr("Ищу лучший пир для подключения"))
        pause(3000) // the node measures fresh peers first
        val peers = peersList().filter { !it.isNull("rtt_ms") }.sortedBy { it.optLong("rtt_ms") }
        if (peers.isEmpty()) finish(tr("пинг пиров ещё измеряется")) else {
            finish(tr("лучший %1\$s (%2\$s мс)", host(peers[0]), peers[0].optLong("rtt_ms")))
            for (p in peers.take(5)) say(tr("%1\$s — %2\$s мс", host(p), p.optLong("rtt_ms")), Mark.INFO)
        }

        // 4. Trackers.
        say(tr("Жду информацию от трекера"))
        val exits = LinkedHashMap<String, Long>()
        val public = HashSet<String>()
        var answered: String? = null
        for (t in prefs.trackerList()) {
            if (!alive()) throw InterruptedException()
            say(tr("спрашиваю трекер %1\$s", t), Mark.INFO)
            val v = Ygg.fetchTracker(t, "/exits") ?: Ygg.fetchTracker(t, "/exits") ?: continue
            answered = answered ?: t
            Ygg.parseExits(v, exits, public)
            if (exits.isNotEmpty()) break
        }
        if (answered == null) finish(tr("трекеры не ответили"), ok = false) else finish(tr("ответил %1\$s", answered))

        say(tr("Получаю список серверов для выхода"))
        prefs.serverList().forEach { exits.putIfAbsent(it, -1) }
        if (exits.isEmpty()) throw Stop(tr("серверов нет: трекеры не ответили, сохранённых серверов нет"))
        State.trackerExits = exits.map { it.key to it.value }
        if (answered != null) State.trackerPublic = public
        State.trackerAt = System.currentTimeMillis()
        State.trackerStatus = tr("серверов %1\$s", exits.size)
        finish(tr("серверов: %1\$s", exits.size))

        // 5. Ping to every server (the node pings everything in its monitor list).
        say(tr("Измеряю пинг до серверов"))
        Ygg.writeMonitors(filesDir, prefs)
        val ping = HashMap<String, Long>()
        val deadline = System.currentTimeMillis() + 25_000
        while (System.currentTimeMillis() < deadline) {
            for ((addr, o) in Ygg.rttByAddr(Ygg.fetchRtt())) {
                if (addr in exits && !o.isNull("rtt_ms")) ping[addr] = o.optLong("avg_ms").takeIf { it > 0 } ?: o.optLong("rtt_ms")
            }
            if (ping.size == exits.size) break
            pause(2000)
        }
        // Exits with CKR first (the whole IP traffic through them), then by ping.
        val pinged = ping.entries.sortedWith(compareBy({ prefs.ckrWanted && it.key !in State.ckrServers }, { it.value }))
        if (pinged.isEmpty()) throw Stop(tr("ни один сервер не ответил на пинг"))
        finish(tr("ответили %1\$s из %2\$s", pinged.size, exits.size))
        for ((a, ms) in pinged) say(tr("%1\$s — %2\$s мс", a, ms), Mark.INFO)
        for (a in exits.keys.filter { it !in ping }) say(tr("%1\$s — нет ответа", a), Mark.INFO)

        // 5b. Access: servers are closed — ours are those with our key and the public ones.
        // Nothing is sent to a server we have no key for (no request behind the user's back).
        say(tr("Проверяю доступ к серверам"))
        val access = java.util.concurrent.ConcurrentHashMap<String, String>()
        pinged.take(12).map { (a, _) ->
            Thread {
                val (code, exp) = Ygg.probeAccess(a, prefs.keyFor(a), ask = false)
                prefs.noteAccess(a, code, exp)
                access[a] = code
            }.apply { start() }
        }.forEach { it.join(45_000) }
        if (!alive()) throw InterruptedException()
        val ranked = pinged.filter { access[it.key] == "ok" }
        for ((a, code) in access) if (code != "ok" && (prefs.isOwn(a) || code == "pending")) say("$a: ${Ygg.accessText(code)}", Mark.INFO)
        if (ranked.isEmpty()) throw NoAccess(tr("нет серверов, к которым есть доступ. Серверы закрыты: получите ключ владельца или запросите доступ («Серверы и ключи» внизу)"))
        finish(tr("доступ есть к %1\$s из %2\$s", ranked.size, pinged.size))

        // 6. Speed of the best ones by ping: connect to each briefly and measure.
        say(tr("Ищу лучший сервер для выхода (пинг и скорость)"))
        val withCkr = ranked.filter { prefs.ckrWanted && it.key in State.ckrServers }
        val candidates = (withCkr.ifEmpty { ranked }).take(3).map { it.key }
        val speed = HashMap<String, Double>()
        for (a in candidates) {
            headline(tr("Проверяю сервер %1\$s", a))
            say(tr("подключаюсь к %1\$s", a), Mark.INFO)
            if (!useServer(a)) { say(tr("%1\$s: VPN к нему не поднялся", a), Mark.INFO); continue }
            val ok = waitFor(45) { Ygg.probeExit() }
            if (ok == null) { say(tr("%1\$s: через туннель не отвечает", a), Mark.INFO); continue }
            var mbps = 0.0
            Ygg.speedTest(true, 4) { mbps = it }
            speed[a] = mbps
            say(tr("%1\$s: пинг %2\$s мс, приём %%.1f Мбит/с", a, ping[a]).format(mbps), Mark.INFO)
        }
        val best = candidates.maxByOrNull { (speed[it] ?: -1.0) * 1000 - (ping[it] ?: 9999) } ?: candidates.first()
        finish(tr("%1\$s · %2\$s мс", best, ping[best]) + (speed[best]?.let { tr(" · %.1f Мбит/с").format(it) } ?: ""))

        // 7. The VPN through the chosen server.
        say(tr("Подключаю VPN через %1\$s", best))
        headline(tr("Подключаю VPN…"))
        if (!useServer(best)) throw Stop(tr("VPN не поднялся (см. логи в расширенном режиме)"))
        waitFor(45) { Ygg.probeExit() } ?: throw Stop(tr("сервер %1\$s не отвечает через туннель", best))
        finish(tr("туннель работает"))

        // 8. The best peer towards the server: the node swaps peers while the ping is high.
        say(tr("Подбираю пир с меньшим пингом и лучшей скоростью до сервера"))
        val swap0 = State.lastSwap
        val until = System.currentTimeMillis() + 25_000
        var lastRtt: String? = null
        while (System.currentTimeMillis() < until) {
            val r = State.serverRtt
            if (r != null && r != lastRtt) { lastRtt = r; headline(tr("Пинг до сервера: %1\$s", r)) }
            if (State.lastSwap != null && State.lastSwap != swap0) say(tr("замена пира: %1\$s", State.lastSwap), Mark.INFO)
            pause(2500)
        }
        val busiest = peersList().maxByOrNull { it.optLong("rx_bps") + it.optLong("tx_bps") }
        finish(tr("пинг до сервера %1\$s", State.serverRtt ?: "?") + (busiest?.let { tr(" через %1\$s", host(it)) } ?: ""))

        // 9. Internet.
        say(tr("Проверяю выход в интернет"))
        val net = Ygg.checkInternet()
        if (!net.startsWith("OK")) throw Stop(tr("интернет через сервер не открывается: %1\$s", net))
        finish(tr("работает"))
        connectedNow()
    }

    /**
     * Our servers — a key we hold, or access the owner approved for this device (the chosen one
     * first): the first with access becomes the exit
     * at once, without the trackers, the ping round and the speed comparison; its own peer (if
     * it has one) becomes the node's peer. False: none of them lets us in — the usual search.
     */
    private fun keyedFlow(): Boolean {
        val cur = Ygg.serverFromText(prefs.server)
        val keyed = (listOfNotNull(cur) + prefs.serverList().mapNotNull { Ygg.serverFromText(it) }).distinct().filter { prefs.isOwn(it) }
        if (keyed.isEmpty()) return false
        say(tr("Есть свой сервер (ключ или одобренный доступ) — другие не ищу"))
        var server: String? = null
        for (a in keyed) {
            val (code, exp) = Ygg.probeAccess(a, prefs.keyFor(a), ask = false)
            prefs.noteAccess(a, code, exp)
            if (!alive()) throw InterruptedException()
            if (code == "ok") { server = a; break }
            say("$a: ${Ygg.accessText(code)}", Mark.INFO)
        }
        if (server == null) {
            finish(tr("ни один не пускает — ищу другие серверы"), ok = false)
            return false
        }
        // The peer the server announced in its answer: saved now, so the node gets it at once.
        State.serverPeers[server]?.let { if (it != prefs.serverPeers(server)) prefs.setServerPeers(server, it) }
        val own = prefs.serverPeers(server)
        finish(server + if (own.isNotEmpty()) tr(" · свой пир") else "")

        say(tr("Подключаю VPN через %1\$s", server))
        headline(tr("Подключаю VPN…"))
        if (!useServer(server)) throw Stop(tr("VPN не поднялся (см. логи в расширенном режиме)"))
        waitFor(45) { Ygg.probeExit() } ?: throw Stop(tr("сервер %1\$s не отвечает через туннель", server))
        finish(tr("туннель работает · %1\$s", Ygg.modeText()))

        if (own.isNotEmpty()) {
            say(tr("Подключаюсь к пиру сервера"))
            val hosts = own.map { it.substringAfter("://").substringBefore('?') }
            val p = waitFor(40) { peersList().firstOrNull { host(it) in hosts } }
            if (p != null) finish("${host(p)}" + (if (!p.isNull("rtt_ms")) tr(" (%1\$s мс)", p.optLong("rtt_ms")) else ""))
            else finish(tr("пир сервера не отвечает — работаю через обычные пиры"), ok = false)
        }

        say(tr("Проверяю выход в интернет"))
        val net = Ygg.checkInternet()
        if (!net.startsWith("OK")) throw Stop(tr("интернет через сервер не открывается: %1\$s", net))
        finish(tr("работает"))
        connectedNow()
        return true
    }

    /**
     * Make [server] the VPN's exit and wait until the VPN points at it (true). The node is not
     * restarted: it reads the server from a file, keeps its peers and paths, and closes the
     * connections through the previous server, so nothing measured afterwards belongs to it.
     */
    private fun useServer(server: String): Boolean {
        if (!alive()) throw InterruptedException()
        prefs.addServer(server)
        prefs.server = server
        prefs.vpnEnabled = true
        YggService.send(this, YggService.ACTION_RECONCILE)
        if (!alive()) {
            // Cancelled right while switching: leave the VPN off as the cancel did.
            prefs.vpnEnabled = false
            YggService.send(this, YggService.ACTION_RECONCILE)
            throw InterruptedException()
        }
        val ok = waitFor(60) {
            val target = State.vpnTarget?.let { Ygg.serverFromText(it) }
            if (target == server && State.vpnActive) true else null
        } != null
        pause(1500) // the node re-reads the server file twice a second
        return ok
    }

    // ------------------------------------------------------------------------------- helpers

    private fun dp(v: Int) = (v * resources.displayMetrics.density).toInt()
    private fun toast(s: String) = Toast.makeText(this, s, Toast.LENGTH_SHORT).show()

    companion object {
        private const val REQ_VPN = 30
        private const val REQ_SCAN = 31
        private val ACCENT = Color.parseColor("#1F6F43")
    }
}
