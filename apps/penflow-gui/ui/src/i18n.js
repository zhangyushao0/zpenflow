// UI strings in English and Simplified Chinese. `language` in the settings
// is "system" (follow Windows' display language), "en" or "zh".
// Messages that come from the engine (errors, peers) stay as they are.

const en = {
    loading: "Loading…",
    navHome: "Home",
    navDisplay: "Display",
    navPen: "Pen buttons",
    navSystem: "System",

    stateStopped: "Paused",
    statePreparing: "Starting",
    stateWaiting: "Waiting for tablet",
    stateConnecting: "Connecting",
    stateConnected: "Connected",
    stateError: "Error",

    heroConnected: "Connected to your tablet",
    penVia: "pen via {pen}",
    heroWaiting: "Waiting for your tablet",
    heroPreparing: "Starting…",
    heroConnecting: "Connecting…",
    heroStopped: "Paused",
    heroError: "Can't connect",
    subWaiting: "Connect the tablet over USB, then open Penflow on it",
    subPreparing: "Starting ADB. The first start can take 10–30 s",
    subStopped: "Penflow isn't accepting connections",
    subError: "Retrying automatically",
    pause: "Pause",
    resume: "Resume",
    reconnect: "Reconnect",
    reconnectTip: "Save the settings and restart the session",

    tileMode: "Display mode",
    tileVideo: "Video",
    tileCodec: "Encoding",
    videoOff: "Off (pen only)",
    primaryMonitor: "Primary monitor",

    mode: "Display mode",
    extend: "Extend",
    duplicate: "Duplicate",
    extendDesc: "Extend: the tablet is a screen of its own",
    duplicateDesc: "Duplicate: the tablet shows your primary monitor",
    screenOff: "Screen off (pen tablet only)",
    screenOffDesc: "The tablet stays dark; pen and touch still work",
    blockTouch: "Block hand gestures",
    blockTouchDesc: "Resting your palm won't tap or scroll; the pen still works",

    vddOk: "Virtual display OK",
    penOk: "Pen driver OK",
    autosave: "Settings save automatically",
    saving: "Saving…",
    saved: "Saved",
    saveFailed: "Couldn't save: {error}",
    relaunching: "Restarting as administrator…",

    errorTitle: "Error",
    lastErrorTitle: "Last error",
    vddMissing: "Virtual display driver not installed",
    vddMissingBody:
        "Extend mode needs it to give the tablet a screen of its own. Windows asks for administrator permission once.",
    vddFailed: "Virtual display driver install failed",
    penMissing: "Pen driver not installed",
    penMissingBody:
        "Without it, drawing apps like Krita miss some strokes and positions are less precise. Windows asks for administrator permission once.",
    penFailed: "Pen driver install failed",
    penOther: "Another tablet's driver is in the way",
    penOtherBody:
        "A driver for another tablet (Huion, Gaomon or similar; device {id}) took the place Penflow's pen driver needs. The pen still works through Windows' built-in pen input, but drawing apps like Krita may occasionally miss a stroke. If you no longer use that tablet: uninstall its driver in Settings → Apps, restart the PC, then click Install here. If you still use it, don't install: that tablet would stop working.",
    install: "Install",
    installing: "Installing…",

    resolution: "Virtual display resolution",
    resolutionDesc: "The tablet's native resolution is the sharpest",
    native: "native",
    custom: "Custom",
    width: "Width",
    height: "Height",
    fps: "Frame rate",
    codec: "Codec",
    codecDesc: "HEVC looks better; try H.264 if the tablet stays black",
    bitrate: "Bitrate",
    applyNext: "Changes apply at the next connection",
    reconnectNow: "Reconnect now",
    duplicateNote: "This mode streams your primary monitor; the virtual display isn't used.",

    penIntro:
        "Choose what the pen's buttons do. For a key, click the key field, then press the key or combination.",
    button1: "Barrel button 1",
    button2: "Barrel button 2",
    button3: "Tertiary button",
    kindNone: "Disabled",
    kindTap: "Tap key",
    kindHold: "Hold key",
    kindMouse: "Mouse button",
    kindEraser: "Eraser",
    eraserDesc: "Switches to the eraser while held",
    pressKey: "Press a key…",
    setKey: "Set key",
    clear: "Clear",
    mouseLeft: "Left",
    mouseMiddle: "Middle",
    mouseRight: "Right",

    autostart: "Start with Windows",
    runAsAdmin: "Run as administrator",
    runAsAdminDesc: "Needed to use the pen in apps running as administrator. {now}",
    elevatedNow: "Now: administrator",
    unelevatedNow: "Now: standard user",
    hud: "Show latency HUD on the tablet",
    hudDesc: "Frame rate and latency in a corner of the tablet; applies at the next connection",
    language: "Language",
    languageSystem: "System default",
    aboutDesc: "If something goes wrong, attach the log file to a GitHub issue.",
    openLogs: "Open log folder",
};

const zh = {
    loading: "正在加载…",
    navHome: "概览",
    navDisplay: "显示",
    navPen: "笔按键",
    navSystem: "系统",

    stateStopped: "已暂停",
    statePreparing: "正在启动",
    stateWaiting: "等待平板",
    stateConnecting: "正在连接",
    stateConnected: "已连接",
    stateError: "出错",

    heroConnected: "已连接到平板",
    penVia: "笔：{pen}",
    heroWaiting: "等待平板连接",
    heroPreparing: "正在启动…",
    heroConnecting: "正在连接…",
    heroStopped: "已暂停",
    heroError: "连接出错",
    subWaiting: "用 USB 连接平板，然后在平板上打开 Penflow",
    subPreparing: "正在启动 ADB，第一次可能需要 10–30 秒",
    subStopped: "Penflow 暂时不接受连接",
    subError: "正在自动重试",
    pause: "暂停",
    resume: "继续",
    reconnect: "重新连接",
    reconnectTip: "保存设置并重新开始会话",

    tileMode: "显示方式",
    tileVideo: "画面",
    tileCodec: "编码",
    videoOff: "关闭（只用笔）",
    primaryMonitor: "主屏幕",

    mode: "显示方式",
    extend: "扩展屏",
    duplicate: "复制主屏",
    extendDesc: "扩展屏：平板是一块独立的屏幕",
    duplicateDesc: "复制主屏：平板显示和主屏一样的画面",
    screenOff: "关闭平板画面（只当数位板用）",
    screenOffDesc: "平板不显示画面，笔和触控照常可用",
    blockTouch: "屏蔽手势",
    blockTouchDesc: "手掌放在平板上不会误触，笔不受影响",

    vddOk: "虚拟显示器正常",
    penOk: "笔驱动正常",
    autosave: "设置会自动保存",
    saving: "正在保存…",
    saved: "已保存",
    saveFailed: "保存失败：{error}",
    relaunching: "正在以管理员身份重启…",

    errorTitle: "出错",
    lastErrorTitle: "上一次出错",
    vddMissing: "虚拟显示器驱动未安装",
    vddMissingBody: "扩展屏模式需要它给平板创建一块独立的屏幕。安装时 Windows 会请求一次管理员权限。",
    vddFailed: "虚拟显示器驱动安装失败",
    penMissing: "笔驱动未安装",
    penMissingBody: "没有它，Krita 等绘图软件会漏掉一些笔画，位置也不够精确。安装时 Windows 会请求一次管理员权限。",
    penFailed: "笔驱动安装失败",
    penOther: "其他数位板驱动占用了笔驱动的位置",
    penOtherBody:
        "电脑上装有其他数位板（高漫、绘王等，设备 {id}）的驱动，它占用了 Penflow 笔驱动的位置。现在笔改用 Windows 自带的方式输入，可以正常用，但 Krita 等绘图软件可能偶尔漏掉笔画。如果不再使用那块数位板：先在「设置 → 应用」里卸载它的驱动，重启电脑，再点这里的「安装」。如果还在用，就不要安装，否则那块数位板会无法使用。",
    install: "安装",
    installing: "正在安装…",

    resolution: "虚拟屏分辨率",
    resolutionDesc: "用平板的原生分辨率最清晰",
    native: "原生",
    custom: "自定义",
    width: "宽度",
    height: "高度",
    fps: "帧率",
    codec: "编码格式",
    codecDesc: "HEVC 画质更好；平板一直黑屏时可以换成 H.264",
    bitrate: "码率",
    applyNext: "修改会在下次连接时生效",
    reconnectNow: "立即重新连接",
    duplicateNote: "这个模式直接传输主屏幕，不使用虚拟显示器。",

    penIntro: "给笔上的按键分配功能。设置键盘按键时，点一下按键框，再按下想要的组合键。",
    button1: "侧键 1",
    button2: "侧键 2",
    button3: "第三键",
    kindNone: "禁用",
    kindTap: "点按按键",
    kindHold: "按住按键",
    kindMouse: "鼠标按键",
    kindEraser: "橡皮擦",
    eraserDesc: "按住时切换成橡皮擦",
    pressKey: "请按下按键…",
    setKey: "设置按键",
    clear: "清除",
    mouseLeft: "左键",
    mouseMiddle: "中键",
    mouseRight: "右键",

    autostart: "开机自动启动",
    runAsAdmin: "以管理员身份运行",
    runAsAdminDesc: "在以管理员身份运行的程序里用笔时需要。{now}",
    elevatedNow: "当前：管理员",
    unelevatedNow: "当前：普通权限",
    hud: "平板上显示延迟浮层",
    hudDesc: "在平板角落显示帧率和延迟，下次连接时生效",
    language: "语言",
    languageSystem: "跟随系统",
    aboutDesc: "遇到问题时，把日志文件附在 GitHub issue 里。",
    openLogs: "打开日志文件夹",
};

const STRINGS = { en, zh };

/** "zh" or "en" for a `language` setting, given Windows' display language. */
export function resolveLanguage(setting, systemIsChinese) {
    if (setting === "zh" || setting === "en") return setting;
    return systemIsChinese ? "zh" : "en";
}

/** A translator for `lang`: t("key", { name: value }). */
export function translator(lang) {
    const table = STRINGS[lang] ?? en;
    return (key, vars) => {
        let s = table[key] ?? en[key] ?? key;
        if (vars) {
            for (const [k, v] of Object.entries(vars)) s = s.replace(`{${k}}`, String(v));
        }
        return s;
    };
}
