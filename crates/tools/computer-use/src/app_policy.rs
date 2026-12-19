//! Computer Use app policy. See computer_use_permissions_347_oracle.mjs for
//! the supported host profile and the separate literal and behavior checks.
use super::permission_model::AppTier;
use once_cell::sync::Lazy;
use regex::Regex;
use std::collections::HashSet;

const BROWSER_IDS: &[&str] = &[
    "com.apple.Safari",
    "com.apple.SafariTechnologyPreview",
    "com.google.Chrome",
    "com.google.Chrome.beta",
    "com.google.Chrome.dev",
    "com.google.Chrome.canary",
    "com.microsoft.edgemac",
    "com.microsoft.edgemac.Beta",
    "com.microsoft.edgemac.Dev",
    "com.microsoft.edgemac.Canary",
    "org.mozilla.firefox",
    "org.mozilla.firefoxdeveloperedition",
    "org.mozilla.nightly",
    "app.zen-browser.zen",
    "io.gitlab.librewolf-community.librewolf",
    "org.waterfoxproject.waterfox",
    "net.mullvad.mullvadbrowser",
    "org.mozilla.floorp",
    "org.chromium.Thorium",
    "org.qutebrowser.qutebrowser",
    "org.chromium.Chromium",
    "com.brave.Browser",
    "com.brave.Browser.beta",
    "com.brave.Browser.nightly",
    "com.operasoftware.Opera",
    "com.operasoftware.OperaGX",
    "com.operasoftware.OperaDeveloper",
    "com.vivaldi.Vivaldi",
    "company.thebrowser.Browser",
    "company.thebrowser.dia",
    "org.torproject.torbrowser",
    "com.duckduckgo.macos.browser",
    "ru.yandex.desktop.yandex-browser",
    "ai.perplexity.comet",
    "com.openai.atlas",
    "com.sigmaos.sigmaos.macos",
    "com.kagi.kagimacOS",
    "com.talon-sec.Work",
    "io.island.Island",
];

const TERMINAL_IDS: &[&str] = &[
    "com.apple.Terminal",
    "com.googlecode.iterm2",
    "dev.warp.Warp-Stable",
    "dev.warp.Warp-Beta",
    "dev.warp.Warp-Preview",
    "com.github.wez.wezterm",
    "org.alacritty",
    "io.alacritty",
    "net.kovidgoyal.kitty",
    "co.zeit.hyper",
    "com.mitchellh.ghostty",
    "org.tabby",
    "com.termius-dmg.mac",
    "dev.commandline.waveterm",
    "com.cmuxterm.app",
    "com.cmuxterm.app.nightly",
    "com.cmuxterm.app.rc",
    "com.microsoft.VSCode",
    "com.microsoft.VSCodeInsiders",
    "com.vscodium",
    "com.todesktop.230313mzl4w4u92",
    "com.exafunction.windsurf",
    "com.exafunction.windsurfNext",
    "dev.kiro.desktop",
    "com.trae.app",
    "cn.trae.app",
    "com.google.antigravity-ide",
    "dev.zed.Zed",
    "dev.zed.Zed-Preview",
    "com.jetbrains.intellij",
    "com.jetbrains.intellij.ce",
    "com.jetbrains.pycharm",
    "com.jetbrains.pycharm.ce",
    "com.jetbrains.WebStorm",
    "com.jetbrains.CLion",
    "com.jetbrains.goland",
    "com.jetbrains.rubymine",
    "com.jetbrains.PhpStorm",
    "com.jetbrains.datagrip",
    "com.jetbrains.rider",
    "com.jetbrains.rider-EAP",
    "com.jetbrains.AppCode",
    "com.jetbrains.rustrover",
    "com.jetbrains.fleet",
    "Fleet.app",
    "com.google.android.studio",
    "com.axosoft.gitkraken",
    "com.sublimetext.4",
    "com.sublimetext.3",
    "org.vim.MacVim",
    "com.neovim.neovim",
    "com.neovide.neovide",
    "org.gnu.Emacs",
    "com.apple.dt.Xcode",
    "org.eclipse.platform.ide",
    "org.netbeans.ide",
    "com.microsoft.visual-studio",
    "org.R-project.R",
    "com.apple.ScriptEditor2",
    "com.apple.Automator",
    "com.apple.shortcuts",
    "com.latenightsw.ScriptDebugger8",
    "com.latenightsw.ScriptDebugger7",
    "com.latenightsw.ScriptDebugger6",
    "com.latenightsw.ScriptDebugger5",
    "com.latenightsw.ScriptDebugger",
    "com.raphaelamorim.rio",
    "org.contourterminal.Contour",
    "com.stairways.keyboardmaestro.editor",
    "com.stairways.keyboardmaestro.engine",
    "org.hammerspoon.Hammerspoon",
    "com.hegenberg.BetterTouchTool",
    "com.hegenberg.bettertouchtool-setapp",
    "com.hegenberg.BetterTouchTool-setapp",
    "org.pqrs.Karabiner-Elements.Settings",
    "org.pqrs.Karabiner-Elements.Preferences",
];

const TRADING_IDS: &[&str] = &[
    "com.webull.desktop.v1",
    "com.webull.trade.mac.v1",
    "com.tastytrade.desktop",
    "com.tradingview.tradingviewapp.desktop",
    "com.fidelity.activetrader",
    "com.fmr.activetrader",
    "com.install4j.5889-6375-8446-2021",
    "com.binance.BinanceDesktop",
    "com.electron.exodus",
    "org.pythonmac.unspecified.Electrum",
    "com.ledger.live",
    "io.trezor.TrezorSuite",
];

const BLOCKED_IDS: &[&str] = &[
    "com.apple.TV",
    "com.apple.Music",
    "com.apple.iBooksX",
    "com.apple.podcasts",
    "com.spotify.client",
    "com.amazon.music",
    "com.tidal.desktop",
    "com.deezer.deezer-desktop",
    "com.pandora.desktop",
    "com.electron.pocket-casts",
    "au.com.shiftyjelly.PocketCasts",
    "tv.plex.desktop",
    "tv.plex.htpc",
    "tv.plex.plexamp",
    "com.amazon.aiv.AIVApp",
    "net.kovidgoyal.calibre",
    "com.amazon.Kindle",
    "com.amazon.Lassen",
    "com.kobo.desktop.Kobo",
    "org.qbittorrent.qBittorrent",
    "org.m0k.transmission",
    "org.deluge",
    "com.biglybt",
    "io.webtorrent.webtorrent",
    "com.bittorrent.uTorrent",
    "com.bitTorrent.utweb",
    "com.bittorrent.BitTorrent",
    "com.frostwire.FrostWire",
];

const BLOCKED_NAMES: &[&str] = &[
    "netflix",
    "disney+",
    "hulu",
    "prime video",
    "apple tv",
    "peacock",
    "paramount+",
    "tubi",
    "crunchyroll",
    "vudu",
    "kindle",
    "apple books",
    "kobo",
    "play books",
    "calibre",
    "libby",
    "readium",
    "audible",
    "libro.fm",
    "speechify",
    "spotify",
    "apple music",
    "amazon music",
    "youtube music",
    "tidal",
    "deezer",
    "pandora",
    "pocket casts",
    "torrent",
    "transmission",
    "deluge",
    "biglybt",
    "tixati",
    "frostwire",
    "naver",
    "reddit",
    "sony music",
    "vegas pro",
    "pitchfork",
    "economist",
    "nytimes",
];

const BLOCKED_EXES: &[&str] = &[
    "plex.exe",
    "plexamp.exe",
    "plex htpc.exe",
    "plexmediaplayer",
    "plexamp",
    "plex-htpc",
    "plex-desktop",
    "plexdesktop",
    "plexhtpc",
];

const KEYBOARD_IDS: &[&str] = &[
    "com.apple.inputmethod.assistivecontrol",
    "com.apple.assistivecontrol",
];

const KEYBOARD_EXES: &[&str] = &[
    "osk.exe",
    "tabtip.exe",
    "textinputhost.exe",
    "windowsinternal.composableshell.experiences.textinput.inputapp.exe",
];

const THIRD_PARTY_KEYBOARD_EXES: &[&str] =
    &["ckeyboard.exe", "hvk.exe", "freevk.exe", "click-n-type.exe"];

const KEYBOARD_LINUX_EXES: &[&str] = &[
    "onboard",
    "florence",
    "xvkbd",
    "matchbox-keyboard",
    "kvkbd",
    "maliit-keyboard",
    "squeekboard",
    "wvkbd-mobintl",
];

const KEYBOARD_COMPACT_NAMES: &[&str] = &[
    "onscreenkeyboard",
    "accessibilitykeyboard",
    "keyboardviewer",
];

const KEYBOARD_NAMES: &[&str] = &["assistive control", "assistivecontrol"];

const SYSTEM_PROMPT_IDS: &[&str] = &[
    "com.apple.usernotificationcenter",
    "com.apple.coreservices.uiagent",
    "com.apple.securityagent",
    "com.apple.localauthentication.uiagent",
    "com.apple.corelocationagent",
    "com.apple.accessibility.universalaccessauthwarn",
    "com.apple.vncguestrequest",
    "com.apple.ssinvitationagent",
    "com.apple.followupui",
    "com.apple.iouiagent",
    "com.apple.notificationcenterui",
];

const SYSTEM_PROMPT_NAMES: &[&str] = &[
    "usernotificationcenter",
    "coreservicesuiagent",
    "securityagent",
    "coreautha",
    "corelocationagent",
    "universalaccessauthwarn",
];

const BROWSER_WINDOWS_IDS: &[&str] = &[
    "Microsoft.MicrosoftEdge.Stable_8wekyb3d8bbwe!MSEDGE",
    "Microsoft.MicrosoftEdge.Beta_8wekyb3d8bbwe!MSEDGE",
    "Microsoft.MicrosoftEdge.Dev_8wekyb3d8bbwe!MSEDGE",
    "Microsoft.MicrosoftEdge.Canary_8wekyb3d8bbwe!MSEDGE",
    "Mozilla.Firefox_n80bbvh6b1yt2!App",
    "TheBrowserCompany.Arc_ttt1ap7aakyb4!App",
];

const TERMINAL_WINDOWS_IDS: &[&str] = &[
    "Microsoft.WindowsTerminal_8wekyb3d8bbwe!App",
    "Microsoft.WindowsTerminalPreview_8wekyb3d8bbwe!App",
    "Microsoft.PowerShell_8wekyb3d8bbwe!App",
    "Microsoft.CommandPalette_8wekyb3d8bbwe!App",
];

const BROWSER_EXES: &[&str] = &[
    "chrome.exe",
    "msedge.exe",
    "firefox.exe",
    "brave.exe",
    "opera.exe",
    "vivaldi.exe",
    "chrome_proxy.exe",
    "msedge_proxy.exe",
    "vivaldi_proxy.exe",
    "chromium.exe",
    "thorium.exe",
    "qutebrowser.exe",
    "palemoon.exe",
    "midori.exe",
    "arc.exe",
    "duckduckgo.exe",
    "zen.exe",
    "librewolf.exe",
    "waterfox.exe",
    "mullvadbrowser.exe",
    "floorp.exe",
    "comet.exe",
    "prismaaccessbrowser.exe",
    "prismabrowser.exe",
    "island.exe",
];

const TERMINAL_EXES: &[&str] = &[
    "cmd.exe",
    "powershell.exe",
    "pwsh.exe",
    "wt.exe",
    "conemu.exe",
    "conemu64.exe",
    "cmder.exe",
    "alacritty.exe",
    "wezterm-gui.exe",
    "warp.exe",
    "hyper.exe",
    "zed.exe",
    "tabby.exe",
    "termius.exe",
    "code.exe",
    "code - insiders.exe",
    "cursor.exe",
    "vscodium.exe",
    "windsurf.exe",
    "devin.exe",
    "devin - next.exe",
    "kiro.exe",
    "trae.exe",
    "trae cn.exe",
    "antigravity ide.exe",
    "sublime_text.exe",
    "devenv.exe",
    "gitkraken.exe",
    "idea64.exe",
    "pycharm64.exe",
    "webstorm64.exe",
    "goland64.exe",
    "clion64.exe",
    "rider64.exe",
    "fleet.exe",
    "rgui.exe",
    "rterm.exe",
    "r.exe",
    "wsl.exe",
    "bash.exe",
    "conhost.exe",
    "openconsole.exe",
    "rio.exe",
    "contour.exe",
    "wave.exe",
    "pterm.exe",
    "putty.exe",
    "puttytel.exe",
    "mobaxterm.exe",
    "mintty.exe",
    "ttermpro.exe",
    "securecrt.exe",
    "xshell.exe",
    "mremoteng.exe",
    "mlterm.exe",
    "gvim.exe",
    "neovide.exe",
    "notepad++.exe",
    "autohotkey.exe",
    "autohotkey32.exe",
    "autohotkey64.exe",
    "autohotkeyu32.exe",
    "autohotkeyu64.exe",
    "regedit.exe",
];

const SHELL_EXES: &[&str] = &[
    "explorer.exe",
    "searchhost.exe",
    "searchapp.exe",
    "searchui.exe",
    "startmenuexperiencehost.exe",
    "shellexperiencehost.exe",
    "taskmgr.exe",
    "powertoys.powerlauncher.exe",
    "powerlauncher.exe",
    "microsoft.cmdpal.ui.exe",
];

const TRADING_EXES: &[&str] = &[
    "webull.exe",
    "tradingview.exe",
    "tws.exe",
    "thinkorswim.exe",
    "binance.exe",
    "ledger live.exe",
    "trezor suite.exe",
];

const BROWSER_LINUX_EXES: &[&str] = &[
    "firefox",
    "firefox-bin",
    "firefox-esr",
    "chrome",
    "google-chrome",
    "chromium",
    "chromium-browser",
    "brave",
    "msedge",
    "microsoft-edge",
    "opera",
    "vivaldi-bin",
    "librewolf",
    "zen",
    "zen-bin",
    "epiphany",
    "falkon",
    "konqueror",
    "vivaldi",
    "browser",
    "edge",
    "librewolf-community",
    "floorp",
    "waterfox",
    "mullvadbrowser",
    "torbrowser-launcher",
    "ungoogled_chromium",
    "thorium",
    "palemoon",
    "midori",
    "qutebrowser",
    "nyxt",
];

const TERMINAL_LINUX_EXES: &[&str] = &[
    "gnome-terminal-server",
    "kgx",
    "ptyxis",
    "konsole",
    "yakuake",
    "xfce4-terminal",
    "mate-terminal",
    "lxterminal",
    "qterminal",
    "terminator",
    "tilix",
    "guake",
    "tilda",
    "xterm",
    "uxterm",
    "rxvt",
    "urxvt",
    "urxvtd",
    "st",
    "alacritty",
    "kitty",
    "wezterm-gui",
    "foot",
    "ghostty",
    "warp",
    "hyper",
    "tabby",
    "waveterm",
    "zed",
    "dolphin",
    "kate",
    "emacs",
    "gvim",
    "vim.gtk3",
    "neovide",
    "geany",
    "code",
    "code-insiders",
    "codium",
    "cursor",
    "windsurf",
    "devin",
    "devin-desktop",
    "devin-desktop-next",
    "kiro",
    "trae",
    "trae-cn",
    "antigravity-ide",
    "sublime_text",
    "idea",
    "pycharm",
    "webstorm",
    "goland",
    "clion",
    "rider",
    "rider.sh",
    "fleet",
    "rustrover",
    "qtcreator",
    "kdevelop",
    "rstudio",
    "matlab",
    "gitkraken",
    "putty",
    "puttytel",
    "intellij-idea-community",
    "intellij-idea-ultimate",
    "pycharm-community",
    "pycharm-professional",
    "phpstorm",
    "sublime-text",
    "three",
    "code-oss",
    "builder",
    "blackbox",
    "wezterm",
    "org.gnome.console",
    "octave",
    "octave-gui",
    "gnome-builder",
    "spyder",
    "spyder3",
    "idle",
    "idle3",
    "idle-python",
    "thonny",
    "jupyter-qtconsole",
    "sakura",
    "terminology",
    "roxterm",
    "cool-retro-term",
    "contour",
    "rio",
    "autokey-gtk",
    "autokey-qt",
    "gnome-session-properties",
    "mate-session-properties",
    "xfce4-session-settings",
    "lxqt-config-session",
    "dconf-editor",
    "deepin-terminal",
    "io.elementary.terminal",
    "mlterm",
    "zutty",
    "pterm",
];

const TRADING_LINUX_EXES: &[&str] = &["tradingview", "tws"];

const BROWSER_NAMES: &[&str] = &[
    "safari",
    "chrome",
    "firefox",
    "microsoft edge",
    "brave",
    "opera",
    "vivaldi",
    "chromium",
    "arc browser",
    "tor browser",
    "duckduckgo",
    "yandex",
    "orion browser",
    "zen browser",
    "librewolf",
    "waterfox",
    "mullvad browser",
    "floorp",
    "comet",
    "atlas browser",
    "sigmaos",
    "dia browser",
    "browser operator",
    "browseroperator",
    "prisma access browser",
    "prisma browser",
    "island browser",
    "island enterprise browser",
];

const TERMINAL_NAMES: &[&str] = &[
    "terminal",
    "iterm",
    "wezterm",
    "alacritty",
    "kitty",
    "ghostty",
    "tabby",
    "termius",
    "autohotkey",
    "script editor",
    "automator",
    "script debugger",
    "keyboard maestro",
    "hammerspoon",
    "bettertouchtool",
    "karabiner-elements",
    "powertoys",
    "powerlauncher",
    "command palette",
    "commandpalette",
    "cmdpal",
    "powershell",
    "cmd.exe",
    "command prompt",
    "git bash",
    "conemu",
    "cmder",
    "visual studio code",
    "visual studio",
    "vscode",
    "vs code",
    "vscodium",
    "cursor",
    "windsurf",
    "intellij",
    "pycharm",
    "webstorm",
    "clion",
    "goland",
    "rubymine",
    "phpstorm",
    "datagrip",
    "rider",
    "appcode",
    "rustrover",
    "fleet",
    "fleetcode",
    "fleet code",
    "fleetdeck",
    "fleet deck",
    "fleetify",
    "android studio",
    "sublime text",
    "notepad++",
    "macvim",
    "neovim",
    "emacs",
    "xcode",
    "eclipse",
    "netbeans",
];

const TRADING_NAMES: &[&str] = &[
    "bloomberg",
    "ameritrade",
    "thinkorswim",
    "schwab",
    "fidelity",
    "e*trade",
    "interactive brokers",
    "trader workstation",
    "tradestation",
    "webull",
    "robinhood",
    "tastytrade",
    "ninjatrader",
    "tradingview",
    "moomoo",
    "tradezero",
    "prorealtime",
    "plus500",
    "saxotrader",
    "oanda",
    "metatrader",
    "forex.com",
    "avaoptions",
    "ctrader",
    "jforex",
    "iq option",
    "olymp trade",
    "binomo",
    "pocket option",
    "raceoption",
    "expertoption",
    "quotex",
    "naga",
    "morgan stanley",
    "ubs neo",
    "eikon",
    "coinbase",
    "kraken",
    "binance",
    "okx",
    "bybit",
    "phemex",
    "stormgain",
    "crypto.com",
    "electrum",
    "ledger live",
    "trezor",
    "guarda",
    "atomic wallet",
    "bitpay",
    "bisq",
    "koinly",
    "cointracker",
    "blockfi",
    "stripe cli",
    "decentraland",
    "axie infinity",
    "gods unchained",
];

fn executable(id: &str) -> String {
    id.rsplit(['/', '\\']).next().unwrap_or("").to_lowercase()
}

// Native IDs may also be executable paths, versioned names or package launchers.
fn executable_aliases<'a>(id: &str, exe: &'a str) -> impl Iterator<Item = &'a str> {
    static VERSION: Lazy<Regex> = Lazy::new(|| Regex::new(r"[-.]?[0-9]+(?:\.[0-9]+)*$").unwrap());
    let unversioned = VERSION.find(exe).map(|m| &exe[..m.start()]);
    let path = id.to_ascii_lowercase();
    let package = if path.starts_with("/snap/bin/") {
        exe.split_once('.').map(|(name, _)| name)
    } else if path.contains("/exports/bin/") {
        exe.rsplit_once('.').map(|(_, name)| name)
    } else {
        None
    };
    [Some(exe), unversioned, package].into_iter().flatten()
}

/// Aliases apply only to explicit denials. Positive grants always retain their
/// original, exact bundle ID, including path and case.
pub(super) fn denial_ids<'a>(ids: impl Iterator<Item = &'a str>) -> HashSet<String> {
    let mut denied = HashSet::new();
    for id in ids {
        let normalized = id.to_lowercase().replace('\\', "/");
        let trimmed = normalized.trim_matches(js_space);
        if trimmed != normalized && !trimmed.is_empty() {
            denied.insert(trimmed.to_owned());
        }
        denied.insert(normalized);
    }
    denied
}

pub(super) fn user_denied(id: &str, denied: &HashSet<String>) -> bool {
    if denied.is_empty() {
        return false;
    }
    let normalized = id.to_lowercase().replace('\\', "/");
    if denied.contains(&normalized) {
        return true;
    }
    let Some((_, exe)) = normalized.rsplit_once('/') else {
        return false;
    };
    if executable_aliases(&normalized, exe).any(|alias| !alias.is_empty() && denied.contains(alias))
    {
        return true;
    }
    let mut stem = exe.strip_suffix(".exe").unwrap_or(exe);
    while !stem.is_empty() {
        if denied.contains(stem) {
            return true;
        }
        let name = stem.trim_end_matches(|c: char| c.is_ascii_digit());
        if name == stem {
            break;
        }
        stem = name.strip_suffix(['-', '.']).unwrap_or(name);
    }
    false
}

pub(super) fn on_screen_keyboard(id: Option<&str>, name: &str) -> bool {
    let name = name.to_lowercase();
    if let Some(id) = id {
        let exe = executable(id);
        if KEYBOARD_IDS.contains(&id.to_lowercase().as_str())
            || KEYBOARD_EXES.contains(&exe.as_str())
            || THIRD_PARTY_KEYBOARD_EXES.contains(&exe.as_str())
            || executable_aliases(id, &exe).any(|alias| KEYBOARD_LINUX_EXES.contains(&alias))
        {
            return true;
        }
    } else if KEYBOARD_IDS.contains(&name.as_str())
        || KEYBOARD_EXES
            .iter()
            .any(|exe| *exe == name || exe.strip_suffix(".exe") == Some(name.as_str()))
    {
        return true;
    }
    let compact: String = name.chars().filter(|&c| c != '-' && !js_space(c)).collect();
    KEYBOARD_NAMES.contains(&name.as_str())
        || KEYBOARD_COMPACT_NAMES
            .iter()
            .any(|fragment| compact.contains(fragment))
}

pub(super) fn system_prompt(id: Option<&str>, name: &str) -> bool {
    let key = id.unwrap_or(name).to_lowercase();
    SYSTEM_PROMPT_IDS.contains(&key.as_str())
        || id.is_none() && SYSTEM_PROMPT_NAMES.contains(&key.as_str())
}

pub fn category(id: Option<&str>, name: &str) -> Option<&'static str> {
    if let Some(id) = id {
        if BROWSER_IDS.iter().any(|browser| {
            id == *browser
                || id
                    .strip_prefix(*browser)
                    .is_some_and(|rest| rest.starts_with('.'))
        }) || BROWSER_WINDOWS_IDS.contains(&id)
        {
            return Some("browser");
        }
        if TERMINAL_IDS.contains(&id) || TERMINAL_WINDOWS_IDS.contains(&id) {
            return Some("terminal");
        }
        if TRADING_IDS.contains(&id) {
            return Some("trading");
        }
        let exe = executable(id);
        if BROWSER_EXES.contains(&exe.as_str()) {
            return Some("browser");
        }
        if TERMINAL_EXES.contains(&exe.as_str()) {
            return Some("terminal");
        }
        if TRADING_EXES.contains(&exe.as_str()) {
            return Some("trading");
        }
        if SHELL_EXES.contains(&exe.as_str()) {
            return Some("shell");
        }
        for alias in executable_aliases(id, &exe) {
            if BROWSER_LINUX_EXES.contains(&alias) {
                return Some("browser");
            }
            if TERMINAL_LINUX_EXES.contains(&alias) {
                return Some("terminal");
            }
            if TRADING_LINUX_EXES.contains(&alias) {
                return Some("trading");
            }
        }
    }
    let name = name.to_lowercase();
    for (words, category) in [
        (TRADING_NAMES, "trading"),
        (BROWSER_NAMES, "browser"),
        (TERMINAL_NAMES, "terminal"),
    ] {
        if words.iter().any(|word| name.contains(word)) {
            return Some(category);
        }
    }
    None
}

pub fn maximum_tier(id: Option<&str>, name: &str) -> AppTier {
    if id.is_some_and(|id| id.starts_with("com.anthropic.claudefordesktop.artifact-app.")) {
        return AppTier::Read;
    }
    match category(id, name) {
        Some("browser" | "trading") => AppTier::Read,
        Some("terminal" | "shell") => AppTier::Click,
        _ => AppTier::Full,
    }
}

fn js_space(c: char) -> bool {
    // ECMAScript \s excludes NEXT LINE, unlike Rust's Unicode White_Space.
    c.is_whitespace() && c != '\u{85}' || c == '\u{feff}'
}

pub fn blocked(id: Option<&str>, name: &str) -> bool {
    static DUET: Lazy<Regex> =
        Lazy::new(|| Regex::new(r"(?i)claude ?duet(?:_[0-9.]+_|[^\\/]*$)").unwrap());
    if on_screen_keyboard(id, name) || system_prompt(id, name) {
        return true;
    }
    if let Some(id) = id {
        if id.starts_with('<')
            || BLOCKED_IDS.contains(&id)
            || executable_aliases(id, &executable(id)).any(|alias| BLOCKED_EXES.contains(&alias))
            || DUET.is_match(id)
        {
            return true;
        }
    }
    let name = name.to_lowercase();
    let compact: String = name.chars().filter(|&c| !js_space(c)).collect();
    BLOCKED_NAMES.iter().any(|word| {
        name.contains(word)
            || word.contains(' ')
                && *word != "play books"
                && compact.contains(&word.replace(' ', ""))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn versioned_apps_and_browser_helpers_inherit_restricted_tiers() {
        for id in [
            "com.google.Chrome.app.fghijk",
            "org.qutebrowser.qutebrowser",
            "/usr/bin/firefox-127.2",
            "/snap/bin/chromium.launcher",
            "/var/lib/flatpak/exports/bin/org.example.epiphany",
            r"C:\Program Files\Browser\CHROME_PROXY.EXE",
            "com.anthropic.claudefordesktop.artifact-app.example",
        ] {
            assert_eq!(maximum_tier(Some(id), "Example"), AppTier::Read, "{id}");
        }
        for id in [
            "dev.kiro.desktop",
            "com.cmuxterm.app.nightly",
            "org.hammerspoon.Hammerspoon",
            "/usr/bin/gnome-terminal-server",
            "wsl.exe",
            "powerlauncher.exe",
        ] {
            assert_eq!(maximum_tier(Some(id), "Example"), AppTier::Click, "{id}");
        }
        assert_eq!(
            maximum_tier(Some("com.google.ChromeOther"), "Example"),
            AppTier::Full
        );
    }

    #[test]
    fn keyboard_and_permission_dialog_owners_are_not_grantable() {
        for id in [
            "com.apple.inputmethod.AssistiveControl",
            r"C:\Windows\system32\OSK.EXE",
            "/usr/bin/onboard",
            "com.apple.SecurityAgent",
            "com.apple.CoreServices.UIAgent",
        ] {
            assert!(blocked(Some(id), "Example"), "{id}");
        }
        assert!(blocked(None, "Accessibility Keyboard"));
        assert!(blocked(None, "CoreServicesUIAgent"));
        assert!(!blocked(Some("org.example.other"), "SecurityAgent"));
        assert!(!blocked(Some("org.example.notes"), "Keyboard shortcuts"));
    }

    #[test]
    fn reference_classification_cases() {
        let fixture: serde_json::Value =
            serde_json::from_str(include_str!("../fixtures/claude-code-2.1.325.json")).unwrap();
        assert_eq!(fixture["version"], "2.1.325");
        for case in fixture["classification"].as_array().unwrap() {
            let id = case["input"]["bundleId"].as_str();
            let name = case["input"]["displayName"].as_str().unwrap();
            assert_eq!(
                category(id, name),
                case["output"]["category"].as_str(),
                "{case}"
            );
            assert_eq!(
                maximum_tier(id, name).as_str(),
                case["output"]["tier"].as_str().unwrap(),
                "{case}"
            );
            assert_eq!(
                blocked(id, name),
                case["output"]["policyDenied"].as_bool().unwrap(),
                "{case}"
            );
        }
    }
}
