---
name: Sola
description: Graphite, as built. 38 px titlebars, 10 px gap grid, 28 px top islands, grey base adapting to wallpaper.
colors: { field-well: "#050505", bg-primary: "#0b0b0b", bg-chrome: "#141414", bg-secondary: "#151515", island: "#1a1a1a", bg-hover: "#1f1f1f", bg-tertiary: "#1f1f1f", selection: "#292929", highlight: "#353535", border: "#2a2a2a", border-subtle: "#1f1f1f", hairline: "#252525", hairline-strong: "#313131", field-edge: "#232323", rim-focus: "#3d3d3d", rim-rest: "#1c1c1c", island-rim: "#353535", text-primary: "#ececec", text-ghost: "#b3b3b3", text-secondary: "#949494", text-tertiary: "#737373", text-muted: "#2a2a2a", accent: "#3dd6f5", on-accent: "#041018", success: "#3ecf8e", warning: "#e8b84a", danger: "#f07178", on-danger: "#1a0608", close-dot: "#ff5f57", sol: "#ffb800", enamel-teal: "#61adb8", enamel-iris: "#7a8ac7", enamel-clay: "#b8856b", enamel-sage: "#75a380", enamel-dusk: "#ad7a94", enamel-olive: "#949e66", enamel-ink: "#6685b3", enamel-brass: "#bd9e66", phosphor-1: "#38fa6b", phosphor-2: "#1febe0", phosphor-3: "#6185ff", phosphor-4: "#c752ff", phosphor-5: "#ff942e" }
typography:
  heading: { fontFamily: "SF Pro Text, Inter, sans-serif", fontSize: "22px", fontWeight: 500 }
  subheading: { fontFamily: "SF Pro Text, Inter, sans-serif", fontSize: "15px", fontWeight: 500 }
  body: { fontFamily: "SF Pro Text, Inter, sans-serif", fontSize: "13px", fontWeight: 400 }
  small: { fontFamily: "SF Pro Text, Inter, sans-serif", fontSize: "12px", fontWeight: 400 }
  caption: { fontFamily: "SF Pro Text, Inter, sans-serif", fontSize: "11px", fontWeight: 400 }
  code: { fontFamily: "Iosevka Term Slab, JetBrains Mono, monospace", fontSize: "12px", fontWeight: 400 }
rounded: { row: "4px", sm: "5px", md: "7px", lg: "10px", window: "12px", xl: "14px", island: "14px", pill: "999px" }
spacing: { 2xs: "2px", xs: "4px", sm: "8px", md: "12px", lg: "16px", xl: "20px", xxl: "24px", gap: "10px", island: "28px", top: "48px", tab-bar: "240px", titlebar: "38px", sidebar: "220px" }
components:
  button-primary: { backgroundColor: "{colors.accent}", textColor: "{colors.on-accent}", rounded: "{rounded.md}", padding: "7px 14px" }
  button-secondary: { backgroundColor: "#1e1e1e", borderColor: "#393939", textColor: "{colors.text-primary}", rounded: "{rounded.md}", padding: "7px 14px" }
  field: { backgroundColor: "{colors.field-well}", borderColor: "{colors.field-edge}", textColor: "{colors.text-primary}", rounded: "{rounded.md}", padding: "7px 12px" }
---

# Design System: Sola

**Graphite, as built.** Neutral grey surfaces on black or an adapted wallpaper, sparse cyan accent, Sol (`#ffb800`) only for the flower and terminal cursor.

- **Visual sheet:** [`design/foundation/`](design/foundation/) · **Tokens:** [`design/tokens.css`](design/tokens.css) · **Iced:** [`docs/manual/design-language.md`](docs/manual/design-language.md)

## Rules

- **Chrome & grid:** 38 px titlebars (close dot, semibold app name, menus, title); no global menubar. 10 px gap; 28 px top islands; tiles and 240 px tab bar start at y 48.
- **Focus:** Focused window uses `rim-focus` (`#3d3d3d`), raised titlebar, red `close-dot`; unfocused dims menus 55% and uses `rim-rest` (`#1c1c1c`).
- **Sparse accent:** Cyan marks field focus, one primary button per view, live work, unread counts. Selected rows use `selection`/`highlight` grey, never cyan.
- **Shape & edges:** Shape before color (ring/diamond/check); top-row meters are 2 px LEDs. Hairlines/rims are opaque white mixes (`7%`/`12%`), never alpha white. Only floats/popovers/cards/modals cast shadows.
- **Bounded measure:** Cap wide-window tables (~980–1020 px) with a side inspector instead of stretching across ultrawide tiles.
- **Materials & tokens:** Enamel names identity, `phosphor-*` is spectrum LEDs; neither reports status. Iced supports linear gradients and 1 px bevels only. Use kit font roles (`ui`, `ui_medium`, `display`, `chrome`, `mono`), `extended_palette()`, `BAR_H` (42 px), 220 px sidebars.
