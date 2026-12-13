#!/usr/bin/env python3
"""WCAG 2.1 AA (>= 4.5:1) contrast gate for extension/ai-tracker@danielmapar/stylesheet.css.

Parses real color, background-color, and gradient stops from stylesheet.css and evaluates
composited foreground-on-background contrast ratios against GNOME Shell's measured dark surfaces:
  menu_bg = rgb(54, 54, 58)
  card_bg = rgb(63, 63, 66)
Also validates dimmed refresh opacity (DIM and REX_DIM from lib/constants.js) across EVERY
normal and dimmed informational surface (both card-over-menu and row-over-card compositing).
"""
import pathlib
import re
import sys

ROOT = pathlib.Path(__file__).resolve().parent.parent
CSS_PATH = ROOT / "extension" / "ai-tracker@danielmapar" / "stylesheet.css"
CONST_PATH = ROOT / "extension" / "ai-tracker@danielmapar" / "lib" / "constants.js"

MENU_BG = (54.0, 54.0, 58.0)
CARD_BG = (63.0, 63.0, 66.0)
WHITE = (255.0, 255.0, 255.0)


def srgb_to_lin(c: float) -> float:
    c = max(0.0, min(255.0, c)) / 255.0
    return c / 12.92 if c <= 0.04045 else ((c + 0.055) / 1.055) ** 2.4


def luminance(rgb: tuple[float, float, float]) -> float:
    return 0.2126 * srgb_to_lin(rgb[0]) + 0.7152 * srgb_to_lin(rgb[1]) + 0.0722 * srgb_to_lin(rgb[2])


def contrast(fg: tuple[float, float, float], bg: tuple[float, float, float]) -> float:
    l1, l2 = sorted([luminance(fg), luminance(bg)], reverse=True)
    return (l1 + 0.05) / (l2 + 0.05)


def blend(fg_rgb: tuple[float, float, float], alpha: float, bg_rgb: tuple[float, float, float]) -> tuple[float, float, float]:
    return tuple(fg_rgb[i] * alpha + bg_rgb[i] * (1.0 - alpha) for i in range(3))


def parse_color(val: str) -> tuple[tuple[float, float, float], float]:
    val = val.strip()
    if val.startswith("#"):
        h = val[1:]
        if len(h) == 3:
            h = "".join(ch * 2 for ch in h)
        if len(h) == 6:
            return (float(int(h[0:2], 16)), float(int(h[2:4], 16)), float(int(h[4:6], 16))), 1.0
    m = re.match(r"rgba?\(\s*([0-9.]+)\s*,\s*([0-9.]+)\s*,\s*([0-9.]+)(?:\s*,\s*([0-9.]+))?\s*\)", val)
    if m:
        r, g, b = float(m.group(1)), float(m.group(2)), float(m.group(3))
        a = float(m.group(4)) if m.group(4) is not None else 1.0
        return (r, g, b), a
    raise ValueError(f"Unsupported color token: {val!r}")


def parse_css(text: str) -> dict[str, dict[str, str]]:
    text = re.sub(r"/\*.*?\*/", "", text, flags=re.S)
    rules: dict[str, dict[str, str]] = {}
    for m in re.finditer(r"([^{}]+)\{([^{}]*)\}", text):
        sels = [re.sub(r"\s+", " ", s.strip()) for s in m.group(1).split(",") if s.strip()]
        props: dict[str, str] = {}
        for decl in m.group(2).split(";"):
            if ":" not in decl:
                continue
            k, v = decl.split(":", 1)
            props[k.strip()] = v.strip()
        for sel in sels:
            rules.setdefault(sel, {}).update(props)
    return rules


def prop(rules: dict[str, dict[str, str]], sel: str, key: str) -> str:
    if sel not in rules or key not in rules[sel]:
        raise KeyError(f"Missing {key!r} on selector {sel!r}")
    return rules[sel][key]


def bg_of(rules: dict[str, dict[str, str]], sel: str, base: tuple[float, float, float]) -> tuple[float, float, float]:
    rgb, a = parse_color(prop(rules, sel, "background-color"))
    return blend(rgb, a, base)


def main() -> int:
    rules = parse_css(CSS_PATH.read_text(encoding="utf-8"))
    const_src = CONST_PATH.read_text(encoding="utf-8")
    dim_m = re.search(r"\bDIM\s*=\s*(\d+)", const_src)
    rex_dim_m = re.search(r"\bREX_DIM\s*=\s*(\d+)", const_src)
    if not dim_m or not rex_dim_m:
        print("FAIL could not parse DIM / REX_DIM from lib/constants.js", file=sys.stderr)
        return 1
    dim_alpha = int(dim_m.group(1)) / 255.0
    rex_dim_alpha = int(rex_dim_m.group(1)) / 255.0

    tabs_bg = bg_of(rules, ".au-tabs", MENU_BG)
    pool_g_bg = bg_of(rules, ".au-pool-gemini", CARD_BG)
    pool_p_bg = bg_of(rules, ".au-pool-partner", CARD_BG)
    rex_bg = bg_of(rules, ".au-rex-dock", MENU_BG)
    rex_warn_bg = bg_of(rules, ".au-rex-dock.au-level-warn", MENU_BG)
    rex_bad_bg = bg_of(rules, ".au-rex-dock.au-level-bad", MENU_BG)
    rex_addr_bg = bg_of(rules, ".au-rex-addr", rex_bg)

    checks: list[tuple[str, float, float]] = []

    def check_fg(name: str, fg_sel: str, bg: tuple[float, float, float], min_ratio: float = 4.5, fg_key: str = "color"):
        rgb, a = parse_color(prop(rules, fg_sel, fg_key))
        eff_fg = blend(rgb, a, bg)
        checks.append((name, contrast(eff_fg, bg), min_ratio))

    def check_dimmed(name: str, fg_sel: str, bg: tuple[float, float, float], opacity: float, min_ratio: float = 4.5):
        rgb, a = parse_color(prop(rules, fg_sel, "color"))
        # Whole-container dimming (e.g. _content dimmed over MENU_BG during refresh)
        eff_fg = blend(blend(rgb, a, bg), opacity, MENU_BG)
        eff_bg = blend(bg, opacity, MENU_BG)
        checks.append((f"{name} (card->menu)", contrast(eff_fg, eff_bg), min_ratio))
        # Child-actor dimming inside an un-dimmed surface (e.g. _pendingFx on a row inside CARD_BG)
        if bg != MENU_BG:
            eff_row_fg = blend(blend(rgb, a, bg), opacity, bg)
            checks.append((f"{name} (row->bg)", contrast(eff_row_fg, bg), min_ratio))

    def check_grad(name: str, sel: str, min_ratio: float = 4.5):
        s_rgb, _ = parse_color(prop(rules, sel, "background-gradient-start"))
        e_rgb, _ = parse_color(prop(rules, sel, "background-gradient-end"))
        m_rgb = tuple((s_rgb[i] + e_rgb[i]) / 2.0 for i in range(3))
        for stop_name, bg in (("start", s_rgb), ("mid", m_rgb), ("end", e_rgb)):
            checks.append((f"{name} ({stop_name})", contrast(WHITE, bg), min_ratio))

    # 1. Tabs & active gradients
    check_fg(".au-tab on .au-tabs", ".au-tab", tabs_bg)
    check_grad(".au-tab-claude:checked", ".au-tab-claude:checked")
    check_grad(".au-tab-codex:checked", ".au-tab-codex:checked")
    check_grad(".au-tab-gemini:checked", ".au-tab-gemini:checked")
    check_grad(".au-claude .au-button-accent", ".au-claude .au-button-accent")
    check_grad(".au-codex .au-button-accent", ".au-codex .au-button-accent")
    check_grad(".au-gemini .au-button-accent", ".au-gemini .au-button-accent")

    # 2. Banners (normal + dimmed)
    for lv in ("ok", "warn", "bad", "idle"):
        b_bg = bg_of(rules, f".au-banner.au-level-{lv}", MENU_BG)
        check_fg(f".au-banner.au-level-{lv} .au-banner-text", f".au-banner.au-level-{lv} .au-banner-text", b_bg)
        check_dimmed(f".au-banner.au-level-{lv} .au-banner-text dimmed", f".au-banner.au-level-{lv} .au-banner-text", b_bg, dim_alpha)

    # 3. Account & plans (normal + dimmed)
    check_fg(".au-account-sub on menu", ".au-account-sub", MENU_BG)
    check_dimmed(".au-account-sub dimmed", ".au-account-sub", MENU_BG, dim_alpha)
    for prov in ("claude", "codex", "gemini"):
        p_bg = bg_of(rules, f".au-{prov} .au-plan", MENU_BG)
        check_fg(f".au-{prov} .au-plan", f".au-{prov} .au-plan", p_bg)
        check_dimmed(f".au-{prov} .au-plan dimmed", f".au-{prov} .au-plan", p_bg, dim_alpha)
    check_fg(".au-account-warning on menu", ".au-account-warning", MENU_BG)

    # 4. Sections, gauges, pools, notices (normal + dimmed refresh states)
    check_fg(".au-section-title on menu", ".au-section-title", MENU_BG)
    check_dimmed(".au-section-title dimmed", ".au-section-title", MENU_BG, dim_alpha)
    check_fg(".au-section-aside on menu", ".au-section-aside", MENU_BG)
    check_dimmed(".au-section-aside dimmed", ".au-section-aside", MENU_BG, dim_alpha)
    check_fg(".au-section-aside.au-section-stale", ".au-section-aside.au-section-stale", MENU_BG)
    check_dimmed(".au-section-aside.au-section-stale dimmed", ".au-section-aside.au-section-stale", MENU_BG, dim_alpha)
    check_fg(".au-muted on menu", ".au-muted", MENU_BG)
    check_dimmed(".au-muted dimmed", ".au-muted", MENU_BG, dim_alpha)
    check_fg(".au-ring-unit on card", ".au-ring-unit", CARD_BG)
    check_dimmed(".au-ring-unit dimmed", ".au-ring-unit", CARD_BG, dim_alpha)
    # R11-09: Verify ring percentages (neutral/ok, warn, bad) across Standard card, Gemini pool & Partner pool (normal + dimmed).
    for parent_name, parent_bg in (("card", CARD_BG), ("gemini pool", pool_g_bg), ("partner pool", pool_p_bg)):
        for lv_name, sel in (
            ("neutral/ok", ".au-ring-pct"),
            ("warn", ".au-ring-stack.au-level-warn .au-ring-pct"),
            ("bad", ".au-ring-stack.au-level-bad .au-ring-pct"),
        ):
            check_fg(f"{sel} ({lv_name}) on {parent_name}", sel, parent_bg)
            check_dimmed(f"{sel} ({lv_name}) on {parent_name} dimmed", sel, parent_bg, dim_alpha)
    check_fg(".au-gauge-when on card", ".au-gauge-when", CARD_BG)
    check_dimmed(".au-gauge-when dimmed", ".au-gauge-when", CARD_BG, dim_alpha)
    check_fg(".au-gauge-pace.au-level-ok", ".au-gauge-pace.au-level-ok", CARD_BG)
    check_fg(".au-gauge-pace.au-level-warn", ".au-gauge-pace.au-level-warn", CARD_BG)
    check_fg(".au-gauge-pace.au-level-bad", ".au-gauge-pace.au-level-bad", CARD_BG)
    # R10-09: Verify small quota-warning captions across standard card, Gemini pool & Partner pool (normal + dimmed).
    for parent_name, parent_bg in (("card", CARD_BG), ("gemini pool", pool_g_bg), ("partner pool", pool_p_bg)):
        for lv in ("ok", "warn", "bad"):
            sel = f".au-gauge-pace-sm.au-level-{lv}"
            check_fg(f"{sel} on {parent_name}", sel, parent_bg)
            check_dimmed(f"{sel} on {parent_name} dimmed", sel, parent_bg, dim_alpha)
    check_fg(".au-gauge-reset-sm on card", ".au-gauge-reset-sm", CARD_BG)
    check_dimmed(".au-gauge-reset-sm dimmed", ".au-gauge-reset-sm", CARD_BG, dim_alpha)
    check_fg(".au-gauge-model-sm on card", ".au-gauge-model-sm", CARD_BG)
    check_dimmed(".au-gauge-model-sm dimmed", ".au-gauge-model-sm", CARD_BG, dim_alpha)
    check_fg(".au-pool-sub on gemini pool", ".au-pool-sub", pool_g_bg)
    check_dimmed(".au-pool-sub gemini dimmed", ".au-pool-sub", pool_g_bg, dim_alpha)
    check_fg(".au-pool-sub on partner pool", ".au-pool-sub", pool_p_bg)
    check_dimmed(".au-pool-sub partner dimmed", ".au-pool-sub", pool_p_bg, dim_alpha)
    check_fg(".au-extra-label on card", ".au-extra-label", CARD_BG)
    check_dimmed(".au-extra-label dimmed", ".au-extra-label", CARD_BG, dim_alpha)
    for lv in ("warn", "bad", "idle"):
        n_bg = bg_of(rules, f".au-notice.au-level-{lv}", CARD_BG)
        check_fg(f".au-notice-text on {lv}", ".au-notice-text", n_bg)
        check_dimmed(f".au-notice-text on {lv} dimmed", ".au-notice-text", n_bg, dim_alpha)
    # R3-12: Test tags nested on ordinary card AND tinted Gemini/partner pool surfaces (normal + dimmed).
    for parent_name, parent_bg in (("card", CARD_BG), ("gemini pool", pool_g_bg), ("partner pool", pool_p_bg)):
        for lv in ("warn", "bad"):
            t_bg = bg_of(rules, f".au-tag.au-level-{lv}", parent_bg)
            check_fg(f".au-tag.au-level-{lv} on {parent_name}", f".au-tag.au-level-{lv}", t_bg)
            check_dimmed(f".au-tag.au-level-{lv} on {parent_name} dimmed", f".au-tag.au-level-{lv}", t_bg, dim_alpha)

    # 5. Tokens, worker rows, timeline, chips, actions (normal + dimmed refresh states)
    check_fg(".au-tile-caption on card", ".au-tile-caption", CARD_BG)
    check_dimmed(".au-tile-caption dimmed", ".au-tile-caption", CARD_BG, dim_alpha)
    check_fg(".au-row-detail on card", ".au-row-detail", CARD_BG)
    check_dimmed(".au-row-detail dimmed", ".au-row-detail", CARD_BG, dim_alpha)
    check_fg(".au-row-hint on card", ".au-row-hint", CARD_BG)
    check_dimmed(".au-row-hint dimmed", ".au-row-hint", CARD_BG, dim_alpha)
    check_fg(".au-row-item on card", ".au-row-item", CARD_BG)
    check_dimmed(".au-row-item dimmed", ".au-row-item", CARD_BG, dim_alpha)
    check_fg(".au-history-text on card", ".au-history-text", CARD_BG)
    check_dimmed(".au-history-text dimmed", ".au-history-text", CARD_BG, dim_alpha)
    check_fg(".au-timeline-tick on card", ".au-timeline-tick", CARD_BG)
    check_dimmed(".au-timeline-tick dimmed", ".au-timeline-tick", CARD_BG, dim_alpha)
    for lv in ("ok", "warn", "bad", "idle"):
        c_bg = bg_of(rules, f".au-chip.au-level-{lv}", CARD_BG)
        check_fg(f".au-chip.au-level-{lv}", f".au-chip.au-level-{lv}", c_bg)
        check_dimmed(f".au-chip.au-level-{lv} dimmed", f".au-chip.au-level-{lv}", c_bg, dim_alpha)
    # R12-12: Check normal AND dimmed resting + :hover row-action contrast for every provider.
    for prov in ("claude", "codex", "gemini"):
        for state_suf in ("", ":hover"):
            sel = f".au-{prov} .au-row-action{state_suf}"
            a_bg = bg_of(rules, sel, CARD_BG)
            checks.append((sel, contrast(WHITE, a_bg), 4.5))
            eff_fg_menu = blend(WHITE, dim_alpha, MENU_BG)
            eff_bg_menu = blend(a_bg, dim_alpha, MENU_BG)
            checks.append((f"{sel} dimmed (card->menu)", contrast(eff_fg_menu, eff_bg_menu), 4.5))
            eff_fg_card = blend(WHITE, dim_alpha, CARD_BG)
            eff_bg_card = blend(a_bg, dim_alpha, CARD_BG)
            checks.append((f"{sel} dimmed (row->card)", contrast(eff_fg_card, eff_bg_card), 4.5))
    armed_bg = bg_of(rules, ".au-root .au-row-action.au-row-action-armed", CARD_BG)
    check_fg(".au-row-action-armed", ".au-root .au-row-action.au-row-action-armed", armed_bg)
    check_dimmed(".au-row-action-armed dimmed", ".au-root .au-row-action.au-row-action-armed", armed_bg, dim_alpha)
    armed_btn_bg = bg_of(rules, ".au-root .au-button.au-button-armed", MENU_BG)
    check_fg(".au-button-armed", ".au-root .au-button.au-button-armed", armed_btn_bg)
    check_dimmed(".au-button-armed dimmed", ".au-root .au-button.au-button-armed", armed_btn_bg, dim_alpha)
    check_fg(".au-action-error on card", ".au-action-error", CARD_BG)

    # 6. Footer & fatal
    check_fg(".au-footer-status on menu", ".au-footer-status", MENU_BG)
    check_dimmed(".au-footer-status dimmed", ".au-footer-status", MENU_BG, dim_alpha)
    check_fg(".au-footer-status.au-footer-ok", ".au-footer-status.au-footer-ok", MENU_BG)
    check_fg(".au-footer-status.au-footer-warn", ".au-footer-status.au-footer-warn", MENU_BG)
    check_fg(".au-quit:hover", ".au-quit:hover", bg_of(rules, ".au-quit:hover", MENU_BG))
    check_fg(".au-empty-text", ".au-empty-text", bg_of(rules, ".au-empty", MENU_BG))

    # 7. Rex dock
    check_fg(".au-rex-summary on dock", ".au-rex-summary", rex_bg)
    check_dimmed(".au-rex-summary dimmed", ".au-rex-summary", rex_bg, rex_dim_alpha)
    check_fg(".au-rex-summary idle", ".au-rex-dock.au-level-idle .au-rex-summary", rex_bg)
    check_dimmed(".au-rex-summary idle dimmed", ".au-rex-dock.au-level-idle .au-rex-summary", rex_bg, rex_dim_alpha)
    check_fg(".au-rex-summary warn", ".au-rex-dock.au-level-warn .au-rex-summary", rex_warn_bg)
    check_fg(".au-rex-summary bad", ".au-rex-dock.au-level-bad .au-rex-summary", rex_bad_bg)
    check_fg(".au-rex-meta-text", ".au-rex-meta-text", rex_bg)
    check_dimmed(".au-rex-meta-text dimmed", ".au-rex-meta-text", rex_bg, rex_dim_alpha)
    check_fg(".au-rex-note", ".au-rex-note", rex_bg)
    check_dimmed(".au-rex-note dimmed", ".au-rex-note", rex_bg, rex_dim_alpha)
    check_fg(".au-rex-ts-warn", ".au-rex-ts-warn", rex_warn_bg)
    check_fg(".au-rex-confirm-note", ".au-rex-confirm-note", rex_bg)
    check_fg(".au-rex-addr-text", ".au-rex-addr-text", rex_addr_bg)
    check_fg(".au-rex-hint-text", ".au-rex-hint-text", rex_addr_bg)
    # R13-09 / Neon R13-04: Verify EVERY Rex action button state (default, primary, warn, danger, armed;
    # resting AND :hover; normal AND dimmed REX_DIM) across neutral, warn, and bad dock backgrounds.
    rex_buttons = [
        (".au-rex-btn", ".au-rex-btn", ".au-rex-btn"),
        (".au-rex-btn:hover", ".au-rex-btn", ".au-rex-btn:hover"),
        (".au-rex-btn-primary", ".au-rex-btn-primary", ".au-rex-btn-primary"),
        (".au-rex-btn-primary:hover", ".au-rex-btn-primary:hover", ".au-rex-btn-primary:hover"),
        (".au-rex-btn-warn", ".au-rex-btn-warn", ".au-rex-btn-warn"),
        (".au-rex-btn-warn:hover", ".au-rex-btn-warn:hover", ".au-rex-btn-warn:hover"),
        (".au-rex-btn-danger", ".au-rex-btn-danger", ".au-rex-btn-danger"),
        (".au-rex-btn-danger:hover", ".au-rex-btn-danger:hover", ".au-rex-btn-danger:hover"),
        (".au-rex-btn.au-row-action-armed", ".au-root .au-rex-btn.au-row-action-armed", ".au-root .au-rex-btn.au-row-action-armed"),
        (".au-rex-btn.au-row-action-armed:hover", ".au-root .au-rex-btn.au-row-action-armed:hover", ".au-root .au-rex-btn.au-row-action-armed:hover"),
    ]
    for dock_name, dock_bg in (("neutral", rex_bg), ("warn", rex_warn_bg), ("bad", rex_bad_bg)):
        for label_name, fg_sel, bg_sel in rex_buttons:
            btn_bg = bg_of(rules, bg_sel, dock_bg)
            check_fg(f"{label_name} on {dock_name} dock", fg_sel, btn_bg, min_ratio=4.6)
            check_dimmed(f"{label_name} on {dock_name} dock dimmed", fg_sel, btn_bg, rex_dim_alpha, min_ratio=4.6)

    failed = [c for c in checks if c[1] < c[2]]
    worst_check = min(checks, key=lambda x: x[1])
    for name, ratio, req in failed:
        print(f"FAIL {name}: {ratio:.2f}:1 < {req:.1f}:1", file=sys.stderr)
    if failed:
        print(f"contrast-check: {len(checks) - len(failed)} passed, {len(failed)} failed", file=sys.stderr)
        return 1
    print(f"contrast-check: {len(checks)} passed, 0 failed (min={worst_check[1]:.2f}:1 on {worst_check[0]})")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
