import React, { useEffect, useState, useCallback, useRef, useMemo } from "react";
import {
    Button,
    Switch,
    Dropdown,
    Option,
    SpinButton,
    Slider,
    Text,
    MessageBar,
    MessageBarBody,
    MessageBarTitle,
    MessageBarActions,
    Spinner,
    Tooltip,
    makeStyles,
    mergeClasses,
    tokens,
    shorthands,
} from "@fluentui/react-components";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { resolveLanguage, translator } from "./i18n.js";
import pkg from "../package.json";

// Surfaces are translucent so the window's Mica backdrop shows through
// (opaque on Windows 10, where there is no Mica).
const CARD_BG = "rgba(255, 255, 255, 0.045)";
const RAIL_BG = "rgba(0, 0, 0, 0.22)";

const useStyles = makeStyles({
    shell: {
        display: "grid",
        gridTemplateColumns: "200px minmax(0, 1fr)",
        height: "100vh",
        color: tokens.colorNeutralForeground1,
    },
    rail: {
        backgroundColor: RAIL_BG,
        display: "flex",
        flexDirection: "column",
        gap: "2px",
        ...shorthands.padding("24px", "8px", "12px"),
    },
    navItem: {
        position: "relative",
        display: "flex",
        alignItems: "center",
        gap: "12px",
        height: "40px",
        ...shorthands.padding("0", "12px"),
        ...shorthands.border("0"),
        ...shorthands.borderRadius("6px"),
        backgroundColor: "transparent",
        color: tokens.colorNeutralForeground2,
        fontSize: "14px",
        fontFamily: "inherit",
        textAlign: "left",
        cursor: "pointer",
        ":hover": { backgroundColor: "rgba(255, 255, 255, 0.06)" },
    },
    navItemOn: {
        backgroundColor: "rgba(255, 255, 255, 0.08)",
        color: tokens.colorNeutralForeground1,
        "::before": {
            content: '""',
            position: "absolute",
            left: "0",
            top: "12px",
            width: "3px",
            height: "16px",
            ...shorthands.borderRadius("2px"),
            backgroundColor: tokens.colorBrandForeground1,
        },
    },
    railStatus: {
        marginTop: "auto",
        display: "flex",
        alignItems: "center",
        gap: "8px",
        ...shorthands.padding("8px", "12px"),
        color: tokens.colorNeutralForeground2,
        fontSize: "13px",
    },
    dot: {
        width: "8px",
        height: "8px",
        ...shorthands.borderRadius("50%"),
        flexShrink: 0,
    },
    main: {
        overflowY: "auto",
        ...shorthands.padding("24px", "28px"),
        display: "flex",
        flexDirection: "column",
        gap: "14px",
    },
    pageTitle: {
        margin: "0 0 2px",
        fontSize: "22px",
        fontWeight: 600,
    },
    intro: {
        margin: "-6px 0 0",
        color: tokens.colorNeutralForeground2,
    },
    card: {
        backgroundColor: CARD_BG,
        ...shorthands.border("1px", "solid", tokens.colorNeutralStroke2),
        ...shorthands.borderRadius("8px"),
        ...shorthands.padding("4px", "20px"),
    },
    hero: {
        display: "flex",
        alignItems: "center",
        gap: "16px",
        ...shorthands.padding("18px", "20px"),
    },
    heroIcon: {
        width: "48px",
        height: "48px",
        flexShrink: 0,
        ...shorthands.borderRadius("10px"),
        display: "flex",
        alignItems: "center",
        justifyContent: "center",
    },
    heroText: { flex: 1, minWidth: 0 },
    heroTitle: { fontSize: "18px", fontWeight: 600 },
    heroSub: {
        marginTop: "2px",
        color: tokens.colorNeutralForeground2,
        overflow: "hidden",
        textOverflow: "ellipsis",
        whiteSpace: "nowrap",
    },
    pauseBtn: {
        backgroundColor: "#f3f3f3",
        color: "#1b1b1b",
        ...shorthands.borderColor("#f3f3f3"),
        ":hover": { backgroundColor: "#e6e6e6", color: "#1b1b1b", ...shorthands.borderColor("#e6e6e6") },
        ":hover:active": { backgroundColor: "#dadada", color: "#1b1b1b" },
    },
    tiles: {
        display: "grid",
        gridTemplateColumns: "repeat(2, minmax(0, 1fr))",
        gap: "12px",
    },
    tile: {
        backgroundColor: CARD_BG,
        ...shorthands.border("1px", "solid", tokens.colorNeutralStroke2),
        ...shorthands.borderRadius("8px"),
        ...shorthands.padding("14px", "16px"),
        minWidth: 0,
    },
    tileLabel: { fontSize: "12px", color: tokens.colorNeutralForeground3 },
    tileValue: {
        marginTop: "6px",
        fontSize: "15px",
        overflow: "hidden",
        textOverflow: "ellipsis",
        whiteSpace: "nowrap",
    },
    row: {
        display: "flex",
        alignItems: "center",
        justifyContent: "space-between",
        gap: "16px",
        minHeight: "58px",
        ...shorthands.padding("8px", "0"),
        boxSizing: "border-box",
        ...shorthands.borderBottom("1px", "solid", tokens.colorNeutralStroke2),
        ":last-child": { ...shorthands.borderBottom("0") },
    },
    rowText: { minWidth: 0 },
    rowDesc: {
        marginTop: "2px",
        fontSize: "12px",
        color: tokens.colorNeutralForeground3,
    },
    rowControl: {
        display: "flex",
        alignItems: "center",
        gap: "8px",
        flexShrink: 0,
    },
    seg: {
        display: "inline-flex",
        ...shorthands.border("1px", "solid", tokens.colorNeutralStroke1),
        ...shorthands.borderRadius("6px"),
        overflow: "hidden",
    },
    segBtn: {
        minWidth: "64px",
        height: "32px",
        ...shorthands.padding("0", "14px"),
        ...shorthands.border("0"),
        backgroundColor: "transparent",
        color: tokens.colorNeutralForeground2,
        fontFamily: "inherit",
        fontSize: "14px",
        cursor: "pointer",
        ":hover": { backgroundColor: "rgba(255, 255, 255, 0.06)" },
        ":not(:first-child)": { ...shorthands.borderLeft("1px", "solid", tokens.colorNeutralStroke1) },
    },
    segBtnOn: {
        backgroundColor: tokens.colorBrandBackground2,
        color: tokens.colorBrandForeground2,
        ":hover": { backgroundColor: tokens.colorBrandBackground2Hover },
    },
    dropdown: { minWidth: "170px" },
    spin: { width: "96px" },
    times: { color: tokens.colorNeutralForeground3 },
    slider: { width: "200px" },
    sliderValue: { width: "76px", textAlign: "right" },
    footer: {
        marginTop: "auto",
        display: "flex",
        alignItems: "center",
        gap: "18px",
        flexWrap: "wrap",
        color: tokens.colorNeutralForeground2,
        fontSize: "13px",
    },
    footerItem: { display: "flex", alignItems: "center", gap: "6px" },
    footerEnd: { marginLeft: "auto" },
    // Pen buttons.
    bindingLabel: { width: "110px", flexShrink: 0 },
    bindingControls: {
        flex: 1,
        display: "flex",
        alignItems: "center",
        gap: "8px",
        flexWrap: "wrap",
    },
    modBtn: {
        height: "28px",
        ...shorthands.padding("0", "10px"),
        ...shorthands.border("1px", "solid", tokens.colorNeutralStroke1),
        ...shorthands.borderRadius("4px"),
        backgroundColor: "transparent",
        color: tokens.colorNeutralForeground2,
        fontFamily: "inherit",
        fontSize: "12px",
        cursor: "pointer",
        ":hover": { backgroundColor: "rgba(255, 255, 255, 0.06)" },
    },
    keyCapture: {
        minWidth: "140px",
        height: "28px",
        ...shorthands.padding("0", "10px"),
        ...shorthands.border("1px", "dashed", tokens.colorNeutralStroke1),
        ...shorthands.borderRadius("4px"),
        backgroundColor: "rgba(0, 0, 0, 0.2)",
        color: tokens.colorNeutralForeground1,
        fontFamily: "'Cascadia Mono', Consolas, monospace",
        fontSize: "12px",
        cursor: "pointer",
        ":hover": { ...shorthands.borderColor(tokens.colorBrandStroke1) },
    },
    keyCaptureOn: {
        ...shorthands.borderStyle("solid"),
        ...shorthands.borderColor(tokens.colorBrandStroke1),
        backgroundColor: tokens.colorBrandBackground2,
        color: tokens.colorBrandForeground2,
    },
    keyCaptureEmpty: { color: tokens.colorNeutralForeground3, fontFamily: "inherit" },
    note: { fontSize: "13px", color: tokens.colorNeutralForeground2 },
    // MessageBar text is one line by default; let long messages wrap.
    wrap: { whiteSpace: "normal", wordBreak: "break-word" },
    about: {
        display: "flex",
        alignItems: "center",
        gap: "12px",
        ...shorthands.padding("14px", "20px"),
    },
});

// ---------- icons (inline so we don't pull in @fluentui/react-icons) ----------

const Svg = ({ size = 18, children, ...rest }) => (
    <svg
        width={size}
        height={size}
        viewBox="0 0 24 24"
        fill="none"
        stroke="currentColor"
        strokeWidth="1.6"
        strokeLinecap="round"
        strokeLinejoin="round"
        aria-hidden="true"
        {...rest}
    >
        {children}
    </svg>
);
const TabletIcon = (p) => (
    <Svg {...p}>
        <rect x="5" y="3" width="14" height="18" rx="2" />
        <path d="M11 18h2" />
    </Svg>
);
const MonitorIcon = (p) => (
    <Svg {...p}>
        <rect x="3" y="4" width="18" height="12" rx="2" />
        <path d="M8 20h8M12 16v4" />
    </Svg>
);
const PenIcon = (p) => (
    <Svg {...p}>
        <path d="M4 20l4-1 11-11-3-3L5 16z" />
        <path d="M14 6l3 3" />
    </Svg>
);
const SlidersIcon = (p) => (
    <Svg {...p}>
        <path d="M4 6h10M18 6h2M4 12h4M12 12h8M4 18h12" />
        <circle cx="16" cy="6" r="2" />
        <circle cx="10" cy="12" r="2" />
        <circle cx="18" cy="18" r="2" />
    </Svg>
);
const ReconnectIcon = (p) => (
    <Svg size={16} strokeWidth="1.8" {...p}>
        <path d="M20 11a8 8 0 1 0-2.3 5.7" />
        <path d="M20 5v6h-6" />
    </Svg>
);
const CheckIcon = () => (
    <Svg size={14} strokeWidth="2.2" stroke="#6ccb5f">
        <path d="M5 12l5 5 9-10" />
    </Svg>
);

// ---------- constants and helpers ----------

const MOD_ORDER = ["Ctrl", "Alt", "Shift", "Win"];
const DEFAULT_RESOLUTION = { width: 2880, height: 1800 };
const RESOLUTION_PRESETS = [
    { key: "2880x1800", width: 2880, height: 1800, native: true },
    { key: "2560x1600", width: 2560, height: 1600 },
    { key: "1920x1200", width: 1920, height: 1200 },
    { key: "1920x1080", width: 1920, height: 1080 },
    { key: "1600x1000", width: 1600, height: 1000 },
    { key: "1280x800", width: 1280, height: 800 },
];

function resolutionKey(r) {
    const key = `${r.width}x${r.height}`;
    return RESOLUTION_PRESETS.some((p) => p.key === key) ? key : "custom";
}

function presetLabel(p, t) {
    return `${p.width}×${p.height}${p.native ? ` (${t("native")})` : ""}`;
}

function numericSpinValue(data) {
    const raw = data.value ?? data.displayValue;
    const value = typeof raw === "number" ? raw : Number(raw);
    return Number.isFinite(value) ? Math.round(value) : null;
}

/** "waiting" covers listening and disconnected: both wait for the tablet. */
function phase(state) {
    switch (state.state) {
        case "connected":
        case "connecting":
        case "preparing":
        case "stopped":
        case "error":
            return state.state;
        case "listening":
        case "disconnected":
            return "waiting";
        default:
            return "preparing";
    }
}

const PHASE_COLOR = {
    connected: "#6ccb5f",
    waiting: "#e8b44c",
    connecting: "#e8b44c",
    preparing: "#a0a0a0",
    stopped: "#a0a0a0",
    error: "#f1707b",
};

function splitKeySpec(spec) {
    const parts = (spec || "").split("+").map((x) => x.trim()).filter(Boolean);
    const mods = [];
    let key = "";
    for (const p of parts) {
        if (MOD_ORDER.includes(p)) mods.push(p);
        else key = p;
    }
    return { mods, key };
}

function joinKeySpec(mods, key) {
    return [...mods, key].filter(Boolean).join("+");
}

/** A Rust `Binding` value as editor state. */
function bindingToState(binding) {
    const s = { kind: binding.kind, mods: [], key: "", mouse: "left" };
    switch (binding.kind) {
        case "key_tap":
        case "key_hold":
            ({ mods: s.mods, key: s.key } = splitKeySpec(binding.key ?? ""));
            break;
        case "key_chord":
            ({ mods: s.mods, key: s.key } = splitKeySpec((binding.keys ?? []).join("+")));
            break;
        case "mouse_button":
            s.mouse = binding.button ?? "left";
            break;
    }
    return s;
}

function stateToBinding(s) {
    switch (s.kind) {
        case "none":          return { kind: "none" };
        case "eraser_toggle": return { kind: "eraser_toggle" };
        case "key_tap":       return { kind: "key_tap", key: joinKeySpec(s.mods, s.key) };
        case "key_hold":      return { kind: "key_hold", key: joinKeySpec(s.mods, s.key) };
        case "key_chord":     return { kind: "key_chord", keys: [...s.mods, s.key].filter(Boolean) };
        case "mouse_button":  return { kind: "mouse_button", button: s.mouse };
    }
}

// ---------- small building blocks ----------

function Segmented({ label, value, options, onChange, styles }) {
    return (
        <div role="radiogroup" aria-label={label} className={styles.seg}>
            {options.map((o) => (
                <button
                    key={o.value}
                    type="button"
                    role="radio"
                    aria-checked={value === o.value}
                    className={mergeClasses(styles.segBtn, value === o.value && styles.segBtnOn)}
                    onClick={() => onChange(o.value)}
                >
                    {o.label}
                </button>
            ))}
        </div>
    );
}

function Row({ title, desc, children, styles }) {
    return (
        <div className={styles.row}>
            <div className={styles.rowText}>
                <div>{title}</div>
                {desc && <div className={styles.rowDesc}>{desc}</div>}
            </div>
            <div className={styles.rowControl}>{children}</div>
        </div>
    );
}

function SwitchRow({ title, desc, checked, onChange, styles }) {
    return (
        <Row title={title} desc={desc} styles={styles}>
            <Switch aria-label={title} checked={checked} onChange={(_, d) => onChange(d.checked)} />
        </Row>
    );
}

// ---------- pages ----------

function HomePage({ ctx }) {
    const { t, styles, status, settings, setSettings, lastError, onToggle, onConnect } = ctx;
    const ph = phase(status);
    const heroTitle = {
        connected: t("heroConnected"),
        waiting: t("heroWaiting"),
        preparing: t("heroPreparing"),
        connecting: t("heroConnecting"),
        stopped: t("heroStopped"),
        error: t("heroError"),
    }[ph];
    const heroSub = {
        connected: [`${status.device_width}×${status.device_height}`, status.peer, status.pen && t("penVia", { pen: status.pen })]
            .filter(Boolean).join(" · "),
        waiting: t("subWaiting"),
        preparing: t("subPreparing"),
        connecting: status.peer ?? "",
        stopped: t("subStopped"),
        error: t("subError"),
    }[ph];
    const iconColors = {
        connected: ["#233a22", "#8fdc84"],
        error: ["#3d2226", "#f1909a"],
    }[ph] ?? ["rgba(255,255,255,0.07)", tokens.colorNeutralForeground2];
    // Pause while running (including retrying after an error), Resume when
    // paused, nothing to press while starting up.
    const actionable = ph === "connected" || ph === "error" || ph === "waiting" || ph === "stopped";
    const isDuplicate = settings.topology === "duplicate";
    const screenOff = isDuplicate && settings.screen_off === true;
    const res = settings.vdd_resolution ?? DEFAULT_RESOLUTION;

    return (
        <>
            <h1 className={styles.pageTitle}>{t("navHome")}</h1>
            <ctx.Banners />
            <section className={mergeClasses(styles.card, styles.hero)}>
                <div
                    className={styles.heroIcon}
                    style={{ backgroundColor: iconColors[0], color: iconColors[1] }}
                >
                    {ph === "preparing" || ph === "connecting"
                        ? <Spinner size="small" />
                        : <TabletIcon size={24} />}
                </div>
                <div className={styles.heroText}>
                    <div className={styles.heroTitle}>{heroTitle}</div>
                    <div className={styles.heroSub} title={heroSub}>{heroSub}</div>
                </div>
                {ph === "connected" && (
                    <Tooltip content={t("reconnectTip")} relationship="description" withArrow>
                        <Button
                            appearance="secondary"
                            icon={<ReconnectIcon />}
                            aria-label={t("reconnect")}
                            onClick={onConnect}
                        />
                    </Tooltip>
                )}
                {actionable && (
                    <Button
                        appearance={ph === "stopped" ? "primary" : "secondary"}
                        className={ph === "connected" ? styles.pauseBtn : undefined}
                        onClick={onToggle}
                    >
                        {ph === "stopped" ? t("resume") : t("pause")}
                    </Button>
                )}
            </section>
            {lastError && (
                <MessageBar intent="error">
                    <MessageBarBody>
                        <MessageBarTitle>
                            {status.state === "error" ? t("errorTitle") : t("lastErrorTitle")}
                        </MessageBarTitle>
                        <span className={styles.wrap}>{lastError}</span>
                    </MessageBarBody>
                </MessageBar>
            )}
            <div className={styles.tiles}>
                <div className={styles.tile}>
                    <div className={styles.tileLabel}>{t("tileVideo")}</div>
                    <div className={styles.tileValue}>
                        {screenOff
                            ? t("videoOff")
                            : `${isDuplicate ? t("primaryMonitor") : `${res.width}×${res.height}`} · ${settings.fps} fps`}
                    </div>
                </div>
                <div className={styles.tile}>
                    <div className={styles.tileLabel}>{t("tileCodec")}</div>
                    <div className={styles.tileValue}>
                        {screenOff
                            ? "—"
                            : `${settings.codec === "hevc" ? "HEVC" : "H.264"} · ${Math.round(settings.bitrate_bps / 1_000_000)} Mbps`}
                    </div>
                </div>
            </div>
            <section className={styles.card}>
                <Row
                    title={t("mode")}
                    desc={isDuplicate ? t("duplicateDesc") : t("extendDesc")}
                    styles={styles}
                >
                    <Segmented
                        label={t("mode")}
                        value={settings.topology ?? "extend"}
                        options={[
                            { value: "extend", label: t("extend") },
                            { value: "duplicate", label: t("duplicate") },
                        ]}
                        onChange={(v) => setSettings({ ...settings, topology: v })}
                        styles={styles}
                    />
                </Row>
                {isDuplicate && (
                    <SwitchRow
                        title={t("blockTouch")}
                        desc={t("blockTouchDesc")}
                        checked={settings.disable_touch === true}
                        onChange={(v) => setSettings({ ...settings, disable_touch: v })}
                        styles={styles}
                    />
                )}
            </section>
            <ctx.Footer />
        </>
    );
}

function DisplayPage({ ctx }) {
    const { t, styles, settings, setSettings, onConnect } = ctx;
    const isDuplicate = settings.topology === "duplicate";
    const screenOff = isDuplicate && settings.screen_off === true;
    const res = settings.vdd_resolution ?? DEFAULT_RESOLUTION;
    const [customPicked, setCustomPicked] = useState(false);
    const resKey = customPicked ? "custom" : resolutionKey(res);
    const setRes = (next) => setSettings({ ...settings, vdd_resolution: next });
    const preset = RESOLUTION_PRESETS.find((p) => p.key === resKey);
    const mbps = Math.round(settings.bitrate_bps / 1_000_000);

    return (
        <>
            <h1 className={styles.pageTitle}>{t("navDisplay")}</h1>
            <section className={styles.card}>
                <Row
                    title={t("mode")}
                    desc={isDuplicate ? t("duplicateDesc") : t("extendDesc")}
                    styles={styles}
                >
                    <Segmented
                        label={t("mode")}
                        value={settings.topology ?? "extend"}
                        options={[
                            { value: "extend", label: t("extend") },
                            { value: "duplicate", label: t("duplicate") },
                        ]}
                        onChange={(v) => setSettings({ ...settings, topology: v })}
                        styles={styles}
                    />
                </Row>
                {!isDuplicate && (
                    <Row title={t("resolution")} desc={t("resolutionDesc")} styles={styles}>
                        <Dropdown
                            aria-label={t("resolution")}
                            className={styles.dropdown}
                            value={preset ? presetLabel(preset, t) : t("custom")}
                            selectedOptions={[resKey]}
                            onOptionSelect={(_, d) => {
                                const p = RESOLUTION_PRESETS.find((x) => x.key === d.optionValue);
                                setCustomPicked(!p);
                                if (p) setRes({ width: p.width, height: p.height });
                            }}
                        >
                            {RESOLUTION_PRESETS.map((p) => (
                                <Option key={p.key} value={p.key}>{presetLabel(p, t)}</Option>
                            ))}
                            <Option value="custom">{t("custom")}</Option>
                        </Dropdown>
                    </Row>
                )}
                {!isDuplicate && resKey === "custom" && (
                    <Row title={t("custom")} styles={styles}>
                        <SpinButton
                            aria-label={t("width")}
                            className={styles.spin}
                            value={res.width}
                            min={640}
                            max={7680}
                            step={2}
                            onChange={(_, d) => {
                                const v = numericSpinValue(d);
                                if (v !== null) setRes({ ...res, width: v });
                            }}
                        />
                        <span className={styles.times}>×</span>
                        <SpinButton
                            aria-label={t("height")}
                            className={styles.spin}
                            value={res.height}
                            min={480}
                            max={4320}
                            step={2}
                            onChange={(_, d) => {
                                const v = numericSpinValue(d);
                                if (v !== null) setRes({ ...res, height: v });
                            }}
                        />
                    </Row>
                )}
                {isDuplicate && (
                    <>
                        <SwitchRow
                            title={t("screenOff")}
                            desc={t("screenOffDesc")}
                            checked={settings.screen_off === true}
                            onChange={(v) => setSettings({ ...settings, screen_off: v })}
                            styles={styles}
                        />
                        <SwitchRow
                            title={t("blockTouch")}
                            desc={t("blockTouchDesc")}
                            checked={settings.disable_touch === true}
                            onChange={(v) => setSettings({ ...settings, disable_touch: v })}
                            styles={styles}
                        />
                    </>
                )}
            </section>
            {!screenOff && (
                <section className={styles.card}>
                    <Row title={t("fps")} styles={styles}>
                        <Segmented
                            label={t("fps")}
                            value={String(settings.fps)}
                            options={["60", "90", "120"].map((v) => ({ value: v, label: v }))}
                            onChange={(v) => setSettings({ ...settings, fps: Number(v) })}
                            styles={styles}
                        />
                    </Row>
                    <Row title={t("codec")} desc={t("codecDesc")} styles={styles}>
                        <Segmented
                            label={t("codec")}
                            value={settings.codec}
                            options={[
                                { value: "hevc", label: "HEVC" },
                                { value: "h264", label: "H.264" },
                            ]}
                            onChange={(v) => setSettings({ ...settings, codec: v })}
                            styles={styles}
                        />
                    </Row>
                    <Row title={t("bitrate")} styles={styles}>
                        <Slider
                            aria-label={t("bitrate")}
                            className={styles.slider}
                            min={5}
                            max={200}
                            step={5}
                            value={Math.min(200, Math.max(5, mbps))}
                            onChange={(_, d) => setSettings({ ...settings, bitrate_bps: d.value * 1_000_000 })}
                        />
                        <span className={styles.sliderValue}>{mbps} Mbps</span>
                    </Row>
                </section>
            )}
            {isDuplicate && <Text className={styles.note}>{t("duplicateNote")}</Text>}
            <div className={styles.footer}>
                <span>{t("applyNext")}</span>
                <Button className={styles.footerEnd} onClick={onConnect}>{t("reconnectNow")}</Button>
            </div>
        </>
    );
}

function BindingRow({ label, slot, onChange, t, styles }) {
    const [capturing, setCapturing] = useState(false);
    const captureRef = useRef(null);
    const kinds = [
        ["none", t("kindNone")],
        ["key_tap", t("kindTap")],
        ["key_hold", t("kindHold")],
        ["mouse_button", t("kindMouse")],
        ["eraser_toggle", t("kindEraser")],
    ];
    const kindLabel = (kinds.find(([k]) => k === slot.kind) ?? [null, slot.kind])[1];
    const setKey = (mods, key) => onChange({ ...slot, mods, key });

    const onKeyDown = (e) => {
        e.preventDefault();
        e.stopPropagation();
        if (["Control", "Shift", "Alt", "Meta"].includes(e.key)) {
            if (slot.kind === "key_hold") {
                setKey([e.key === "Meta" ? "Win" : e.key === "Control" ? "Ctrl" : e.key], "");
                setCapturing(false);
            }
            return;
        }
        const mods = [];
        if (e.ctrlKey) mods.push("Ctrl");
        if (e.altKey) mods.push("Alt");
        if (e.shiftKey) mods.push("Shift");
        if (e.metaKey) mods.push("Win");
        let key = e.key;
        if (key === " ") key = "Space";
        else if (key.length === 1) key = key.toUpperCase();
        setKey(mods, key);
        setCapturing(false);
    };

    let detail = null;
    if (slot.kind === "eraser_toggle") {
        detail = <span className={styles.rowDesc}>{t("eraserDesc")}</span>;
    } else if (slot.kind === "mouse_button") {
        detail = (
            <Segmented
                label={t("kindMouse")}
                value={slot.mouse}
                options={[
                    { value: "left", label: t("mouseLeft") },
                    { value: "middle", label: t("mouseMiddle") },
                    { value: "right", label: t("mouseRight") },
                ]}
                onChange={(v) => onChange({ ...slot, mouse: v })}
                styles={styles}
            />
        );
    } else if (slot.kind !== "none") {
        const combo = joinKeySpec(slot.mods, slot.key);
        detail = (
            <>
                <button
                    type="button"
                    className={mergeClasses(
                        styles.keyCapture,
                        capturing && styles.keyCaptureOn,
                        !combo && !capturing && styles.keyCaptureEmpty,
                    )}
                    onClick={() => setCapturing(true)}
                    onKeyDown={capturing ? onKeyDown : undefined}
                    onBlur={() => setCapturing(false)}
                >
                    {capturing ? t("pressKey") : combo || t("setKey")}
                </button>
                {combo && (
                    <button
                        type="button"
                        className={styles.modBtn}
                        aria-label={t("clear")}
                        title={t("clear")}
                        onClick={() => onChange({ ...slot, mods: [], key: "" })}
                    >
                        ✕
                    </button>
                )}
            </>
        );
    }

    return (
        <div className={styles.row}>
            <div className={styles.bindingLabel}>{label}</div>
            <div className={styles.bindingControls}>
                <Dropdown
                    aria-label={label}
                    className={styles.dropdown}
                    value={kindLabel}
                    selectedOptions={[slot.kind]}
                    onOptionSelect={(_, d) => onChange({ ...slot, kind: d.optionValue })}
                >
                    {kinds.map(([k, l]) => (
                        <Option key={k} value={k}>{l}</Option>
                    ))}
                </Dropdown>
                {detail}
            </div>
        </div>
    );
}

function PenPage({ ctx }) {
    const { t, styles, slots, setSlots } = ctx;
    const labels = [t("button1"), t("button2"), t("button3")];
    return (
        <>
            <h1 className={styles.pageTitle}>{t("navPen")}</h1>
            <p className={styles.intro}>{t("penIntro")}</p>
            <section className={styles.card}>
                {labels.map((label, idx) => (
                    <BindingRow
                        key={idx}
                        label={label}
                        slot={slots[idx]}
                        onChange={(next) => {
                            const ns = [...slots];
                            ns[idx] = next;
                            setSlots(ns);
                        }}
                        t={t}
                        styles={styles}
                    />
                ))}
            </section>
        </>
    );
}

function SystemPage({ ctx }) {
    const { t, styles, settings, setSettings, elevated } = ctx;
    const languages = [
        ["system", t("languageSystem")],
        ["en", "English"],
        ["zh", "简体中文"],
    ];
    const language = settings.language ?? "system";
    return (
        <>
            <h1 className={styles.pageTitle}>{t("navSystem")}</h1>
            <section className={styles.card}>
                <SwitchRow
                    title={t("autostart")}
                    checked={settings.autostart}
                    onChange={(v) => setSettings({ ...settings, autostart: v })}
                    styles={styles}
                />
                <SwitchRow
                    title={t("runAsAdmin")}
                    desc={t("runAsAdminDesc", { now: elevated ? t("elevatedNow") : t("unelevatedNow") })}
                    checked={settings.run_as_admin}
                    onChange={(v) => setSettings({ ...settings, run_as_admin: v })}
                    styles={styles}
                />
                <SwitchRow
                    title={t("hud")}
                    desc={t("hudDesc")}
                    checked={settings.hud_enabled !== false}
                    onChange={(v) => setSettings({ ...settings, hud_enabled: v })}
                    styles={styles}
                />
                <Row title={t("language")} styles={styles}>
                    <Dropdown
                        aria-label={t("language")}
                        className={styles.dropdown}
                        value={(languages.find(([k]) => k === language) ?? languages[0])[1]}
                        selectedOptions={[language]}
                        onOptionSelect={(_, d) => setSettings({ ...settings, language: d.optionValue })}
                    >
                        {languages.map(([k, l]) => (
                            <Option key={k} value={k}>{l}</Option>
                        ))}
                    </Dropdown>
                </Row>
            </section>
            <section className={mergeClasses(styles.card, styles.about)}>
                <div style={{ flex: 1 }}>
                    <div>Penflow {pkg.version}</div>
                    <div className={styles.rowDesc}>{t("aboutDesc")}</div>
                </div>
                <Button onClick={() => invoke("open_log_folder").catch(() => {})}>{t("openLogs")}</Button>
            </section>
        </>
    );
}

// ---------- app ----------

const PAGES = [
    { id: "home", label: "navHome", Icon: TabletIcon, Page: HomePage },
    { id: "display", label: "navDisplay", Icon: MonitorIcon, Page: DisplayPage },
    { id: "pen", label: "navPen", Icon: PenIcon, Page: PenPage },
    { id: "system", label: "navSystem", Icon: SlidersIcon, Page: SystemPage },
];

export default function App() {
    const styles = useStyles();
    const [page, setPage] = useState("home");
    const [status, setStatus] = useState({ state: "stopped" });
    // The most recent error, kept after the service moves on to retrying
    // ("Preparing", "Waiting for tablet") so it can still be read. Cleared
    // once a session connects or the service is paused.
    const [lastError, setLastError] = useState("");
    const [settings, setSettings] = useState(null);
    const [systemChinese, setSystemChinese] = useState(
        () => (navigator.language || "").toLowerCase().startsWith("zh"),
    );
    const [slots, setSlots] = useState([
        { kind: "key_hold", mods: ["Ctrl"], key: "", mouse: "left" },
        { kind: "key_hold", mods: ["Shift"], key: "", mouse: "left" },
        { kind: "key_tap", mods: [], key: "E", mouse: "left" },
    ]);
    const [saveMsg, setSaveMsg] = useState(null);
    const [elevated, setElevated] = useState(false);
    const [vddInstalled, setVddInstalled] = useState(true);
    const [vddInstalling, setVddInstalling] = useState(false);
    const [vddInstallError, setVddInstallError] = useState("");
    const [vmultiInstalled, setVmultiInstalled] = useState(true);
    const [vmultiInstalling, setVmultiInstalling] = useState(false);
    const [vmultiInstallError, setVmultiInstallError] = useState("");
    // Hardware ID of another tablet driver's VMulti (Huion / Gaomon) when
    // it sits where Penflow's should be; "" when there is none.
    const [vmultiOther, setVmultiOther] = useState("");
    // Skip the first auto-save pass so loading settings from disk doesn't
    // immediately round-trip them back.
    const skipNextAutoSaveRef = useRef(true);
    // The last persisted run_as_admin, so the UAC relaunch only happens on
    // the off→on transition.
    const prevRunAsAdminRef = useRef(false);

    const lang = resolveLanguage(settings?.language ?? "system", systemChinese);
    const t = useMemo(() => translator(lang), [lang]);
    useEffect(() => {
        document.documentElement.lang = lang === "zh" ? "zh-CN" : "en";
    }, [lang]);

    useEffect(() => {
        (async () => {
            try { setSystemChinese(await invoke("system_language_is_chinese")); } catch {}
            const s = await invoke("get_settings");
            prevRunAsAdminRef.current = !!s.run_as_admin;
            setSettings(s);
            setSlots([
                bindingToState(s.bindings.button_0),
                bindingToState(s.bindings.button_1),
                bindingToState(s.bindings.button_2),
            ]);
            try { setElevated(await invoke("is_elevated")); } catch {}
            try { setStatus(await invoke("get_status")); } catch {}
            try { setVddInstalled(await invoke("is_vdd_installed")); } catch {}
            try { setVmultiInstalled(await invoke("is_vmulti_installed")); } catch {}
            try { setVmultiOther((await invoke("vmulti_other_driver")) ?? ""); } catch {}
        })();
        const unlistenP = listen("service-state", (ev) => setStatus(ev.payload));
        return () => { unlistenP.then((fn) => fn()).catch(() => {}); };
    }, []);

    useEffect(() => {
        if (status.state === "error") setLastError(status.message);
        else if (status.state === "connected" || status.state === "stopped") setLastError("");
    }, [status]);

    const installDriver = useCallback(async (command, check, setBusy, setErr, setOk) => {
        setBusy(true);
        setErr("");
        try {
            await invoke(command);
            setOk(await invoke(check));
        } catch (e) {
            setErr(String(e));
        } finally {
            setBusy(false);
        }
    }, []);

    // Persist the settings and button bindings. Used by the debounced
    // auto-save and by Reconnect, which flushes pending changes first.
    const persistSettings = useCallback(async () => {
        if (!settings) return;
        const next = {
            ...settings,
            bindings: {
                button_0: stateToBinding(slots[0]),
                button_1: stateToBinding(slots[1]),
                button_2: stateToBinding(slots[2]),
            },
        };
        setSaveMsg({ key: "saving" });
        try {
            await invoke("save_settings", { new: next });
            setSaveMsg({ key: "saved" });
            const wasOn = prevRunAsAdminRef.current;
            prevRunAsAdminRef.current = !!next.run_as_admin;
            if (next.run_as_admin && !wasOn && !(await invoke("is_elevated"))) {
                setSaveMsg({ key: "relaunching" });
                await invoke("relaunch_as_admin");
            }
        } catch (e) {
            setSaveMsg({ key: "saveFailed", error: String(e) });
        }
    }, [settings, slots]);

    useEffect(() => {
        if (!settings) return;
        if (skipNextAutoSaveRef.current) {
            skipNextAutoSaveRef.current = false;
            return;
        }
        const timer = setTimeout(persistSettings, 400);
        return () => clearTimeout(timer);
    }, [persistSettings, settings]);

    useEffect(() => {
        if (saveMsg?.key === "saved" || saveMsg?.key === "saveFailed") {
            const timer = setTimeout(() => setSaveMsg(null), 3000);
            return () => clearTimeout(timer);
        }
    }, [saveMsg]);

    // Pause / Resume. Resume flushes a pending save first so a setting
    // changed in the last 400 ms reaches the new session.
    const onToggle = useCallback(async () => {
        const cur = await invoke("get_status");
        if (cur.state === "stopped") {
            await persistSettings();
            await invoke("start_service");
        } else {
            await invoke("stop_service");
        }
    }, [persistSettings]);

    // Save, then restart the service so the settings apply now.
    const onConnect = useCallback(async () => {
        await persistSettings();
        const cur = await invoke("get_status");
        if (cur.state !== "stopped") await invoke("stop_service");
        await invoke("start_service");
    }, [persistSettings]);

    if (!settings) {
        return (
            <div style={{ padding: 28 }}>
                <Text>{t("loading")}</Text>
            </div>
        );
    }

    const ph = phase(status);
    const shortState = {
        connected: t("stateConnected"),
        waiting: t("stateWaiting"),
        preparing: t("statePreparing"),
        connecting: t("stateConnecting"),
        stopped: t("stateStopped"),
        error: t("stateError"),
    }[ph];

    const Banners = () => (
        <>
            {!vddInstalled && (
                <MessageBar intent={vddInstallError ? "error" : "warning"}>
                    <MessageBarBody>
                        <MessageBarTitle>{vddInstallError ? t("vddFailed") : t("vddMissing")}</MessageBarTitle>
                        <span className={styles.wrap}>{vddInstallError || t("vddMissingBody")}</span>
                    </MessageBarBody>
                    <MessageBarActions>
                        {vddInstalling ? (
                            <Spinner size="tiny" label={t("installing")} />
                        ) : (
                            <Button
                                appearance="primary"
                                onClick={() =>
                                    installDriver("install_vdd", "is_vdd_installed",
                                        setVddInstalling, setVddInstallError, setVddInstalled)}
                            >
                                {t("install")}
                            </Button>
                        )}
                    </MessageBarActions>
                </MessageBar>
            )}
            {!vmultiInstalled && (
                <MessageBar intent={vmultiInstallError ? "error" : "warning"}>
                    <MessageBarBody>
                        <MessageBarTitle>
                            {vmultiInstallError ? t("penFailed") : vmultiOther ? t("penOther") : t("penMissing")}
                        </MessageBarTitle>
                        <span className={styles.wrap}>
                            {vmultiInstallError
                                || (vmultiOther ? t("penOtherBody", { id: vmultiOther }) : t("penMissingBody"))}
                        </span>
                    </MessageBarBody>
                    <MessageBarActions>
                        {vmultiInstalling ? (
                            <Spinner size="tiny" label={t("installing")} />
                        ) : (
                            <Button
                                appearance="primary"
                                onClick={() =>
                                    installDriver("install_vmulti", "is_vmulti_installed",
                                        setVmultiInstalling, setVmultiInstallError, setVmultiInstalled)}
                            >
                                {t("install")}
                            </Button>
                        )}
                    </MessageBarActions>
                </MessageBar>
            )}
        </>
    );

    const Footer = () => (
        <div className={styles.footer}>
            {vddInstalled && (
                <span className={styles.footerItem}><CheckIcon />{t("vddOk")}</span>
            )}
            {vmultiInstalled && (
                <span className={styles.footerItem}><CheckIcon />{t("penOk")}</span>
            )}
            <span className={styles.footerEnd}>
                {saveMsg ? t(saveMsg.key, { error: saveMsg.error }) : t("autosave")}
            </span>
        </div>
    );

    const ctx = {
        t, styles, status, settings, setSettings, slots, setSlots, lastError,
        elevated, onToggle, onConnect, Banners, Footer,
    };
    const current = PAGES.find((p) => p.id === page) ?? PAGES[0];

    return (
        <div className={styles.shell}>
            <nav className={styles.rail} aria-label="Penflow">
                {PAGES.map(({ id, label, Icon }) => (
                    <button
                        key={id}
                        type="button"
                        aria-current={page === id ? "page" : undefined}
                        className={mergeClasses(styles.navItem, page === id && styles.navItemOn)}
                        onClick={() => setPage(id)}
                    >
                        <Icon />
                        {t(label)}
                    </button>
                ))}
                <div className={styles.railStatus} title={shortState}>
                    <span className={styles.dot} style={{ backgroundColor: PHASE_COLOR[ph] }} />
                    {shortState}
                </div>
            </nav>
            <main className={styles.main}>
                <current.Page ctx={ctx} />
            </main>
        </div>
    );
}
