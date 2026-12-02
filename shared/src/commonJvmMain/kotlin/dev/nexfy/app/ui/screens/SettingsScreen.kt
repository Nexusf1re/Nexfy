package dev.nexfy.app.ui.screens

import coil3.compose.LocalPlatformContext
import dev.nexfy.app.ui.appVersion
import dev.nexfy.app.ui.design.LocalPointer
import androidx.compose.ui.text.font.FontWeight
import dev.nexfy.app.ui.design.awaitShown

import androidx.compose.animation.core.animateFloatAsState
import androidx.compose.foundation.background
import androidx.compose.foundation.interaction.MutableInteractionSource
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxHeight
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.selection.toggleable
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.rounded.ArrowBack
import androidx.compose.material.icons.automirrored.rounded.HelpOutline
import androidx.compose.material.icons.automirrored.rounded.KeyboardArrowRight
import androidx.compose.material.icons.automirrored.rounded.OpenInNew
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.OutlinedTextFieldDefaults
import androidx.compose.material3.Switch
import androidx.compose.material3.SwitchDefaults
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableLongStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.foundation.clickable
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.alpha
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Brush
import androidx.compose.ui.graphics.lerp
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import dev.nexfy.app.LyricsSize
import dev.nexfy.app.ThemeMode
import dev.nexfy.app.ui.AppActions
import dev.nexfy.app.ui.Route
import dev.nexfy.app.ui.design.LocalBottomSpace
import dev.nexfy.app.ui.design.Motion
import dev.nexfy.app.ui.design.springPress
import dev.nexfy.app.ui.design.PillButton
import dev.nexfy.app.ui.design.PillSelector
import dev.nexfy.app.ui.design.RoundIconButton
import dev.nexfy.app.ui.design.rememberHaptics
import dev.nexfy.app.ui.design.systemAnimationsOff
import dev.nexfy.app.ui.openInBrowser
import dev.nexfy.app.ui.rememberUpdateOffer
import dev.nexfy.app.ui.theme.accentColor
import kotlinx.coroutines.delay
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.launch
import uniffi.nexfy_core.AudioQuality
import uniffi.nexfy_core.WebApp
import uniffi.nexfy_core.WebStatus

@Composable
fun SettingsScreen(actions: AppActions, modifier: Modifier = Modifier) {
    val c = MaterialTheme.colorScheme
    var message by remember { mutableStateOf<String?>(null) }

    Column(
        modifier.verticalScroll(rememberScrollState()).padding(horizontal = 20.dp)
            .padding(bottom = LocalBottomSpace.current),
        verticalArrangement = Arrangement.spacedBy(14.dp),
    ) {
        Row(Modifier.padding(top = 8.dp), verticalAlignment = Alignment.CenterVertically) {
            RoundIconButton(Icons.AutoMirrored.Rounded.ArrowBack, "Voltar", { actions.back() }, container = c.background)
        }
        Text("Ajustes", fontSize = 34.sp, style = MaterialTheme.typography.headlineLarge)
        message?.let { Text(it, color = accentColor()) }

        // Pending while this install is behind: it stays until the update is in.
        val update = rememberUpdateOffer(actions.services)
        update?.let { release ->
            Row(
                Modifier.fillMaxWidth().clip(RoundedCornerShape(24.dp)).background(accentColor().copy(.14f))
                    .padding(start = 18.dp, end = 12.dp, top = 14.dp, bottom = 14.dp),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                Column(Modifier.weight(1f)) {
                    Text("Atualização disponível", style = MaterialTheme.typography.titleMedium)
                    Text("Nexfy ${release.version} · você tem a ${actions.services.updates?.installed}", color = c.onSurfaceVariant, fontSize = 13.sp)
                }
                PillButton("Atualizar", { actions.showUpdate.value = true })
            }
        }

        EqualizerCard(actions)
        AccountSection(actions) { message = it }
        SoundSection(actions)
        AppearanceSection(actions)
        BehaviourSection(actions)
        if (LocalPointer.current) KeysSection()
        StorageSection(actions)
        AboutSection(actions)
    }
}

/** What to call the machine the app runs on, in the settings' own words. */
@Composable
private fun hereWord() = if (LocalPointer.current) "neste computador" else "neste celular"

/** Spotify sign-in for playback, and the two Web API apps. [onMessage] reports how a sign-in went. */
@Composable
private fun AccountSection(actions: AppActions, onMessage: (String) -> Unit) {
    val c = MaterialTheme.colorScheme
    val scope = rememberCoroutineScope()
    val context = LocalPlatformContext.current
    val core = actions.core
    var user by remember { mutableStateOf<String?>(null) }
    var web by remember { mutableStateOf<WebStatus?>(null) }
    var clientId by remember { mutableStateOf("") }
    var reload by remember { mutableIntStateOf(0) }
    /** Counts sign-ins started, so a replaced one does not report over the new one. */
    var signIns by remember { mutableIntStateOf(0) }

    LaunchedEffect(reload) {
        user = runCatching { core.restoreSession() }.getOrNull()
        web = core.webStatus().also { if (clientId.isEmpty()) clientId = it.personalClientId.orEmpty() }
    }

    /**
     * Run a browser sign-in and report how it went. Tried again while one
     * still waits, the core ends the old one: only the latest speaks.
     */
    fun signIn(label: String, begin: suspend () -> String, finish: suspend () -> Unit) {
        val attempt = ++signIns
        scope.launch {
            val outcome = try {
                val url = begin()
                actions.services.keepingAwake {
                    actions.openBrowser(url)
                    onMessage("Aguardando o Spotify no navegador…")
                    finish()
                }
                "$label conectado"
            } catch (e: Exception) {
                e.message ?: "Erro no login"
            }
            if (attempt == signIns) onMessage(outcome)
            reload++
        }
    }

    val status = web
    Section("Conta", "Spotify para tocar; a Web API para biblioteca e busca.") {
        Group("Spotify", "Toca as músicas ${hereWord()}. Precisa de Spotify Premium.") {
            StatusRow(if (user != null) "Conectado como $user" else "Não conectado", user != null)
            if (user == null) {
                PillButton("Entrar com Spotify", { signIn("Spotify", { core.beginLogin() }, { core.finishLogin() }) })
            }
        }
        HorizontalDivider(color = c.outlineVariant)
        Group("App pessoal", "Tua própria cota da Web API: biblioteca e busca mais rápidas.") {
            // How to make the app: the dashboard link, the redirect to copy and common snags.
            Row(
                Modifier.fillMaxWidth().clip(RoundedCornerShape(16.dp)).background(accentColor().copy(.12f))
                    .clickable { actions.open(Route.Guide) }
                    .padding(horizontal = 14.dp, vertical = 12.dp),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                Icon(Icons.AutoMirrored.Rounded.HelpOutline, null, tint = accentColor(), modifier = Modifier.size(20.dp))
                Column(Modifier.weight(1f).padding(horizontal = 12.dp)) {
                    Text("Como criar o seu app", color = c.onSurface, fontSize = 14.sp)
                    Text("Passo a passo e dúvidas comuns", color = c.onSurfaceVariant, fontSize = 12.sp)
                }
                Icon(Icons.AutoMirrored.Rounded.KeyboardArrowRight, null, tint = c.onSurfaceVariant)
            }
            OutlinedTextField(
                value = clientId,
                onValueChange = { clientId = it.trim() },
                label = { Text("Client ID") },
                supportingText = { Text("Redirect URI: http://127.0.0.1:8989/login") },
                singleLine = true,
                shape = RoundedCornerShape(16.dp),
                colors = OutlinedTextFieldDefaults.colors(focusedBorderColor = c.primary, unfocusedBorderColor = c.outline, focusedLabelColor = c.onSurface),
                modifier = Modifier.fillMaxWidth(),
            )
            Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                PillButton("Salvar", {
                    scope.launch {
                        core.setPersonalClientId(clientId.ifBlank { null })
                        onMessage("Client ID salvo")
                        reload++
                    }
                }, filled = false)
                AccountButton(
                    signedIn = status?.personalSignedIn == true,
                    enabled = status?.personalClientId != null,
                    onSignIn = { signIn("App pessoal", { core.beginWebLogin(WebApp.PERSONAL) }, { core.finishWebLogin(WebApp.PERSONAL) }) },
                    onSignOut = { scope.launch { core.webSignOut(WebApp.PERSONAL); reload++ } },
                )
            }
        }
        HorizontalDivider(color = c.outlineVariant)
        Group("App compartilhado", "Playlists da própria Spotify (Daily Mix, editoriais) e busca de playlists.") {
            StatusRow(if (status?.sharedSignedIn == true) "Conectado" else "Não conectado", status?.sharedSignedIn == true)
            AccountButton(
                signedIn = status?.sharedSignedIn == true,
                enabled = true,
                onSignIn = { signIn("App compartilhado", { core.beginWebLogin(WebApp.SHARED) }, { core.finishWebLogin(WebApp.SHARED) }) },
                onSignOut = { scope.launch { core.webSignOut(WebApp.SHARED); reload++ } },
            )
        }
    }
}

/**
 * The equalizer, up top where it is seen: its live curve, what it is set
 * to and a switch. Tapping the card opens the full screen.
 */
@Composable
private fun EqualizerCard(actions: AppActions) {
    val c = MaterialTheme.colorScheme
    val core = actions.core
    val accent = accentColor()
    val haptics = rememberHaptics()
    // Read again on each visit: the equalizer screen replaces this one.
    var eq by remember { mutableStateOf(core.equalizer()) }
    val playback by actions.services.bridge.local.collectAsState()
    val glow by animateFloatAsState(if (eq.enabled) 1f else 0f, Motion.standard(), label = "glow")
    val source = remember { MutableInteractionSource() }
    Column(
        Modifier.fillMaxWidth().springPress(source).clip(RoundedCornerShape(28.dp))
            .background(Brush.linearGradient(listOf(lerp(c.surfaceVariant, accent, .3f * glow), c.surfaceVariant)))
            .clickable(source, null) { actions.open(Route.Equalizer) }
            .padding(start = 18.dp, end = 18.dp, top = 18.dp, bottom = 14.dp),
    ) {
        Row(verticalAlignment = Alignment.CenterVertically) {
            Column(Modifier.weight(1f)) {
                Text("Equalizador", style = MaterialTheme.typography.titleLarge)
                Text(
                    if (!eq.enabled) "Desligado" else eq.preset ?: "Personalizado",
                    color = lerp(c.onSurfaceVariant, accent, glow), fontSize = 14.sp,
                )
            }
            Switch(
                eq.enabled,
                onCheckedChange = { on ->
                    haptics.tick()
                    core.setEqualizer(on, eq.preampDb, eq.gainsDb)
                    eq = core.equalizer()
                },
                colors = SwitchDefaults.colors(checkedTrackColor = accent, checkedThumbColor = c.background),
            )
        }
        EqualizerPreview(eq.gainsDb, eq.enabled, playback.playing, Modifier.fillMaxWidth().height(104.dp).padding(vertical = 8.dp))
        Row(verticalAlignment = Alignment.CenterVertically) {
            Text("10 faixas, presets e os seus ajustes", color = c.onSurfaceVariant, fontSize = 13.sp, modifier = Modifier.weight(1f))
            Icon(Icons.AutoMirrored.Rounded.KeyboardArrowRight, null, tint = c.onSurfaceVariant)
        }
    }
}

/** Stream quality and volume normalisation, for what plays on this phone. */
@Composable
private fun SoundSection(actions: AppActions) {
    val c = MaterialTheme.colorScheme
    val core = actions.core
    var sound by remember { mutableStateOf(core.soundSettings()) }
    Section("Som", "Como as músicas tocam ${hereWord()}.") {
        Choice("Qualidade de áudio", listOf(AudioQuality.AUTO, AudioQuality.NORMAL, AudioQuality.HIGH), sound.quality, {
            when (it) {
                AudioQuality.AUTO -> "Automática"
                AudioQuality.NORMAL -> "Normal"
                AudioQuality.HIGH -> "Alta"
            }
        }) {
            core.setAudioQuality(it)
            sound = core.soundSettings()
        }
        // What the choice means, and what Auto picked for the network now. A
        // new choice plays from the next song.
        Text(
            when (sound.quality) {
                AudioQuality.AUTO -> "Alta no Wi-Fi, normal nos dados móveis. Agora: " +
                    (if (sound.activeQuality == AudioQuality.NORMAL) "normal." else "alta.")
                AudioQuality.NORMAL -> "160 kbps. Gasta menos dados."
                AudioQuality.HIGH -> "320 kbps, para quem tem Premium."
            },
            color = c.onSurfaceVariant, fontSize = 13.sp,
        )
        Toggle("Normalizar volume", "Deixa as músicas num volume parecido.", sound.normalize, {
            core.setNormalize(it)
            sound = core.soundSettings()
        })
    }
}

/** Theme, the accent, the backdrop, motion and lyrics size. All apply at once. */
@Composable
private fun AppearanceSection(actions: AppActions) {
    val library = actions.services.library
    val context = LocalPlatformContext.current
    val theme by library.themeMode.collectAsState()
    val coverAccent by library.coverAccent.collectAsState()
    val backdrop by library.animatedBackdrop.collectAsState()
    val reduce by library.reduceMotion.collectAsState()
    val lyrics by library.lyricsSize.collectAsState()
    // With the system's animations removed, motion is reduced either way.
    val systemStill = remember { systemAnimationsOff(context) }
    Section("Aparência", "Tema, cores e movimento.") {
        Choice("Tema", ThemeMode.entries, theme, ThemeMode::label, library::setThemeMode)
        Toggle("Cor da música", "Os destaques pegam a cor da capa que está tocando.", coverAccent, library::setCoverAccent)
        Toggle("Fundo animado", "As cores da capa se movem no player e nas páginas. Desligado, poupa bateria.", backdrop, library::setAnimatedBackdrop)
        Toggle(
            "Reduzir animações",
            if (systemStill) "As animações do sistema estão desligadas." else "Transições mais curtas e simples.",
            reduce || systemStill,
            enabled = !systemStill,
            onChange = library::setReduceMotion,
        )
        Choice("Tamanho da letra", LyricsSize.entries, lyrics, LyricsSize::label, library::setLyricsSize)
    }
}

/** How the app behaves around playback and touch. */
@Composable
private fun BehaviourSection(actions: AppActions) {
    val library = actions.services.library
    val addedBy by library.showAddedBy.collectAsState()
    val haptics by library.haptics.collectAsState()
    val swipeBack by library.swipeBack.collectAsState()
    Section("Reprodução e comportamento", "O que as listas mostram e como o app responde ao toque.") {
        Toggle("Mostrar quem adicionou", "A foto de quem pôs cada música, em playlists compartilhadas e na fila.", addedBy, library::setShowAddedBy)
        if (!LocalPointer.current) {
            Toggle("Vibração", "Uma vibração leve nos toques e gestos.", haptics, library::setHaptics)
            Toggle("Voltar arrastando", "Arraste uma página para o lado, de qualquer ponto, para voltar.", swipeBack, library::setSwipeBack)
        }
        TranslatorEmail(library)
    }
}

/** The keys the window answers, and the mouse's own gestures. */
private val Keys = listOf(
    "Espaço" to "Tocar ou pausar",
    "Ctrl + → / ←" to "Próxima ou anterior",
    "Shift + → / ←" to "Avançar ou voltar 10 segundos",
    "Ctrl + ↑ / ↓" to "Volume",
    "Ctrl + M" to "Sem som, e de volta",
    "Ctrl + S" to "Aleatório",
    "Ctrl + R" to "Repetir",
    "Ctrl + L" to "Letra ao lado",
    "F11" to "Tocando agora",
    "Ctrl + F, ou só digitar" to "Buscar",
    "Ctrl + 1 / 2 / 3" to "Início, Buscar, Biblioteca",
    "Ctrl + ," to "Ajustes",
    "Esc, Alt + ←" to "Voltar",
    "Roda do mouse na barra" to "Volume",
    "Botão voltar do mouse" to "Voltar",
)

/** On a computer: the shortcuts, so they need not be guessed. */
@Composable
private fun KeysSection() {
    val c = MaterialTheme.colorScheme
    Section("Teclado e mouse", "Atalhos que funcionam em qualquer página, fora de um campo de texto.") {
        Column {
            Keys.forEach { (keys, what) ->
                Row(Modifier.fillMaxWidth().padding(vertical = 5.dp), verticalAlignment = Alignment.CenterVertically) {
                    Text(what, Modifier.weight(1f), color = c.onSurface, fontSize = 14.sp)
                    Text(
                        keys,
                        Modifier.clip(RoundedCornerShape(8.dp)).background(c.onSurface.copy(alpha = .07f))
                            .padding(horizontal = 9.dp, vertical = 3.dp),
                        color = c.onSurfaceVariant, fontSize = 12.sp, fontWeight = FontWeight.Medium,
                    )
                }
            }
        }
    }
}

/** App name and version. */
@Composable
private fun AboutSection(actions: AppActions) {
    val c = MaterialTheme.colorScheme
    val context = LocalPlatformContext.current
    val scope = rememberCoroutineScope()
    val updates = actions.services.updates
    val version = remember { appVersion(context)?.let { "Versão $it" } }
    var checking by remember { mutableStateOf(false) }
    var answer by remember { mutableStateOf<String?>(null) }
    Section("Sobre", "Um app pessoal para ouvir o Spotify no Android.") {
        Column {
            Text("Nexfy", style = MaterialTheme.typography.titleMedium)
            version?.let { Text(it, color = c.onSurfaceVariant, fontSize = 13.sp) }
        }
        if (updates != null) PillButton(if (checking) "Procurando…" else "Procurar atualização", {
            if (checking) return@PillButton
            checking = true
            answer = null
            scope.launch {
                answer = try {
                    val release = updates.check()
                    if (release != null) {
                        actions.showUpdate.value = true
                        null
                    } else {
                        "Você já tem a versão mais recente"
                    }
                } catch (e: CancellationException) {
                    throw e
                } catch (_: Exception) {
                    "Não deu para consultar o GitHub agora"
                }
                checking = false
            }
        }, filled = false)
        answer?.let { Text(it, color = c.onSurfaceVariant, fontSize = 13.sp) }
        PillButton("Ver as versões no GitHub", {
            openInBrowser(context, RELEASES_URL)
        }, icon = Icons.AutoMirrored.Rounded.OpenInNew, filled = false)
        Text(
            "Todas as versões, com o que mudou em cada uma e o APK para baixar à mão.",
            color = c.onSurfaceVariant, fontSize = 13.sp,
        )
    }
}

/** The releases page: what each version changed, and its APK. */
private const val RELEASES_URL = "https://github.com/Nexusf1re/Nexfy/releases"

@Composable
internal fun Section(title: String, description: String, content: @Composable () -> Unit) {
    val c = MaterialTheme.colorScheme
    Column(
        Modifier.fillMaxWidth().clip(RoundedCornerShape(24.dp)).background(c.surfaceVariant).padding(18.dp),
        verticalArrangement = Arrangement.spacedBy(12.dp),
    ) {
        Column {
            Text(title, style = MaterialTheme.typography.titleMedium)
            Text(description, color = c.onSurfaceVariant, fontSize = 13.sp)
        }
        content()
    }
}

/** A titled part of a section, for sections that hold several things (the accounts). */
@Composable
private fun Group(title: String, description: String, content: @Composable () -> Unit) {
    val c = MaterialTheme.colorScheme
    Column(verticalArrangement = Arrangement.spacedBy(10.dp)) {
        Column {
            Text(title, fontSize = 14.sp)
            Text(description, color = c.onSurfaceVariant, fontSize = 13.sp)
        }
        content()
    }
}

/** An on/off setting: the whole row toggles it. */
@Composable
private fun Toggle(title: String, description: String?, checked: Boolean, onChange: (Boolean) -> Unit, enabled: Boolean = true) {
    val c = MaterialTheme.colorScheme
    val haptics = rememberHaptics()
    Row(
        Modifier.fillMaxWidth().clip(RoundedCornerShape(12.dp))
            .toggleable(checked, enabled = enabled, role = Role.Switch) {
                haptics.tick()
                onChange(it)
            }
            .padding(vertical = 4.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Column(Modifier.weight(1f).padding(end = 12.dp)) {
            Text(title, fontSize = 14.sp)
            description?.let { Text(it, color = c.onSurfaceVariant, fontSize = 13.sp) }
        }
        Switch(checked, onCheckedChange = null, enabled = enabled)
    }
}

/** A choice among a few options, as a segmented selector under its title. */
@Composable
private fun <T> Choice(title: String, options: List<T>, selected: T, label: (T) -> String, onSelect: (T) -> Unit) {
    Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
        Text(title, fontSize = 14.sp)
        PillSelector(options, selected, label, onSelect, Modifier.fillMaxWidth())
    }
}

@Composable
internal fun StatusRow(text: String, ok: Boolean) {
    Row(verticalAlignment = Alignment.CenterVertically) {
        Box(
            Modifier.padding(end = 8.dp).clip(CircleShape)
                .background(if (ok) accentColor() else MaterialTheme.colorScheme.outline)
                .padding(4.dp),
        )
        Text(text, fontSize = 14.sp)
    }
}

@Composable
private fun AccountButton(signedIn: Boolean, enabled: Boolean, onSignIn: () -> Unit, onSignOut: () -> Unit) {
    if (signedIn) PillButton("Sair", onSignOut, filled = false) else PillButton("Entrar", onSignIn, enabled = enabled)
}

private val Limits = listOf(1L, 2L, 5L, 10L).map { it * 1024 * 1024 * 1024 }

private fun gb(bytes: Long) = "%.1f GB".format(bytes / (1024.0 * 1024 * 1024)).replace('.', ',')

/**
 * What the phone keeps: the songs (their size limit, the kept ones and the
 * downloads), the covers and the pages' data, each to clear on its own.
 */
@Composable
private fun StorageSection(actions: AppActions) {
    val c = MaterialTheme.colorScheme
    val core = actions.core
    val library = actions.services.library
    val context = LocalPlatformContext.current
    val images = remember { coil3.SingletonImageLoader.get(context) }
    var info by remember { mutableStateOf(core.cacheInfo()) }
    var covers by remember { mutableLongStateOf(images.diskCache?.size ?: 0L) }
    var chosen by remember { mutableStateOf(info.limitBytes.toLong()) }
    var confirmClear by remember { mutableStateOf(false) }
    val prefetch by library.prefetchQueue.collectAsState()
    val mobile by library.mobileDownloads.collectAsState()
    val pointer = LocalPointer.current
    // Downloads fill it in the background: keep the numbers live.
    LaunchedEffect(Unit) {
        while (true) {
            info = core.cacheInfo()
            covers = images.diskCache?.size ?: 0L
            delay(3_000)
            awaitShown()
        }
    }
    Section(
        "Armazenamento",
        "As músicas no aparelho tocam sem internet. As das playlists mantidas nunca saem para abrir espaço.",
    ) {
        val used = info.usedBytes.toLong()
        Text("${size(used)} de ${gb(chosen)}", style = MaterialTheme.typography.titleMedium)
        Box(Modifier.fillMaxWidth().height(6.dp).clip(CircleShape).background(c.outline)) {
            Box(
                Modifier.fillMaxWidth((used.toFloat() / chosen).coerceIn(0f, 1f)).fillMaxHeight()
                    .clip(CircleShape).background(accentColor()),
            )
        }
        if (info.keptBytes > 0uL) {
            Text("${size(info.keptBytes.toLong())} das playlists mantidas", color = c.onSurfaceVariant, fontSize = 13.sp)
        }
        PillSelector(Limits, chosen, { gb(it).removeSuffix(",0 GB") + " GB" }, {
            chosen = it
            core.setCacheLimit(it.toULong())
            info = core.cacheInfo()
        }, Modifier.fillMaxWidth())
        Toggle("Baixar as próximas da fila", null, prefetch, library::setPrefetchQueue)
        // A computer has no mobile data to spare.
        if (!LocalPointer.current) {
            Toggle("Baixar também nos dados móveis", "Sem isso, só no Wi-Fi. Gasta o plano de dados.", mobile, library::setMobileDownloads)
        }
        PillButton("Apagar músicas baixadas", { confirmClear = true }, filled = false)
        HorizontalDivider(color = c.outline.copy(alpha = .5f))
        StorageLine("Capas", "Voltam a baixar quando aparecem.", covers) {
            images.diskCache?.clear()
            images.memoryCache?.clear()
            covers = images.diskCache?.size ?: 0L
        }
        StorageLine("Dados das páginas", "Playlists, álbuns e artistas guardados para abrir na hora e sem internet.", info.dataBytes.toLong()) {
            core.clearDataCache()
            info = core.cacheInfo()
        }
    }
    if (confirmClear) {
        AlertDialog(
            onDismissRequest = { confirmClear = false },
            title = { Text("Apagar músicas baixadas?") },
            text = {
                val again = if (pointer) "voltam a baixar" else "voltam a baixar no Wi-Fi"
                Text("Libera ${size(info.usedBytes.toLong())}. As playlists mantidas no aparelho $again.")
            },
            confirmButton = {
                TextButton({
                    core.clearAudioCache()
                    info = core.cacheInfo()
                    confirmClear = false
                }) { Text("Apagar") }
            },
            dismissButton = { TextButton({ confirmClear = false }) { Text("Cancelar") } },
        )
    }
}

/** One kind of stored data: what it is, how much, and clearing it. */
@Composable
private fun StorageLine(title: String, description: String, bytes: Long, onClear: () -> Unit) {
    val c = MaterialTheme.colorScheme
    Row(Modifier.fillMaxWidth(), verticalAlignment = Alignment.CenterVertically) {
        Column(Modifier.weight(1f).padding(end = 12.dp)) {
            Text("$title · ${size(bytes)}", fontSize = 14.sp)
            Text(description, color = c.onSurfaceVariant, fontSize = 13.sp)
        }
        PillButton("Limpar", onClear, filled = false, enabled = bytes > 0)
    }
}

/** Megabytes below a gigabyte, so a small cache does not read "0,0 GB". */
private fun size(bytes: Long) =
    if (bytes >= 1024L * 1024 * 1024) gb(bytes) else "${bytes / (1024 * 1024)} MB"

/**
 * The translator's free allowance is counted per person: 5 000 characters a
 * day for anyone, ten times that for whoever gives an email. It is sent to
 * the translation service and nowhere else, and a song is translated once.
 */
@Composable
private fun TranslatorEmail(library: dev.nexfy.app.LibraryPrefs) {
    val c = MaterialTheme.colorScheme
    val saved by library.translateEmail.collectAsState()
    var email by remember(saved) { mutableStateOf(saved) }
    Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
        Text("Tradução da letra", fontSize = 14.sp)
        Text(
            "A tradução vem do MyMemory, que é gratuito e dá uma cota de caracteres por dia " +
                "a cada pessoa: sem email, umas 3 letras por dia; com um email, umas 30. " +
                "Ele vai só junto do pedido de tradução, não cria conta nem senha, e fica " +
                "guardado neste aparelho. Cada música é traduzida uma vez e guardada.",
            color = c.onSurfaceVariant, fontSize = 13.sp,
        )
        OutlinedTextField(
            value = email,
            onValueChange = { email = it },
            label = { Text("Email (opcional)") },
            singleLine = true,
            shape = RoundedCornerShape(16.dp),
            colors = OutlinedTextFieldDefaults.colors(focusedBorderColor = c.primary, unfocusedBorderColor = c.outline, focusedLabelColor = c.onSurface),
            modifier = Modifier.fillMaxWidth(),
        )
        if (email.trim() != saved) {
            PillButton("Salvar email", { library.setTranslateEmail(email) }, filled = false)
        }
    }
}
