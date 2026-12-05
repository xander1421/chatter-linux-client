# Chatter design language (desktop and tablet)

Set by the owner and cofounder designer on 2026-11-27, starting from the section-card sidebar (release 60). Every screen follows these rules. Phone layouts keep their own spacing where noted. Mockups live in the PR description of client #74.

## Page and containers

- **Page:** pure OLED black (`Colors.background`) in dark mode. No ambient tinted wash on desktop or tablet.
- **Containers:** content sits in framed containers on the black page. A container has:
  - radius `Spacing.radius-panel` (12 px);
  - a 1 px `Colors.border` rim;
  - an inset of `Spacing.panel-gutter` (8 px) from the window edge and from its neighbours.

  Examples: the chat column, the thread panel, details panes and settings pages. Inside, a container stays black unless it is a card.
- **Cards:** grouped content inside a sidebar or panel, such as section cards, settings groups, member lists and the pinned bar. A card has:
  - fill `Colors.surface-card`;
  - radius `Spacing.radius-panel`;
  - `Spacing.sm` inner padding;
  - an 8 px gap between cards.

  Cards never touch a container edge; they keep the gutter.
- **Radius ladder:** window `radius-window` (18) → containers and cards `radius-panel` (12) → controls inside cards `radius-control` (8) → pills and fully rounded chips `radius-full`. Inner radius = outer radius − gap. Message bubbles keep `radius-bubble` / `radius-bubble-joint`.
- **Floating chrome:** a header island or composer island inside a container sits one gutter (8 px) in from the container edge on every side. It is a `GlassSurface` with the same rim. No full-width flat slabs, and no square-cornered bars that span a container edge to edge.

## Type and labels

- Card or group headers: 11 px uppercase, letter-spacing 0.06 em, `Colors.text-muted`, semibold. Emoji are not uppercased.
- Titles in a header island: 14 px semibold. Subtitles: 11 px muted.
- Row title: 13 px semibold. Row preview: 12 px muted.

## Colour

- **Accent** (`Colors.primary`, teal) is reserved for:
  - the primary action on a screen;
  - the selected state (row fill at `tint-strong`, focus ring);
  - unread badges;
  - links.
- It is **not** used for decorative stripes, labels or eyebrows. In particular, no coloured left "accent rail" on rounded cards. A quoted, pinned or replied-to message shows its sender name in `text-secondary` and no rule (owner 2026-11-28: no vertical lines in quotes).
- **Muted states** use neutral fills (`surface-control`), never accent.
- **No literal colours** in components. Use theme tokens only.

## Controls

- Buttons come only from the shared families: `Button`, `HeaderButton`, `IconAction` (enforced by the `screens_do_not_define_private_button_families` test).
- No grey control fills (owner 2026-11-27: the `surface-control` grey reads as "bad grey"). Static controls, chips and standalone text inputs are transparent on their surface with a 1 px `Colors.border` rim and `radius-control` (8). `surface-control` is only a transient hover/pressed tint. Cards keep `surface-card`.
- The composer keeps its owner-approved form (2026-11-27): one glass pill whose text field is transparent on the glass (no grey fill). While typing, emoji and attach rise ABOVE the pill as separate floating controls with empty space between them; they are not pulled into a grey band inside the pill. The thread panel uses the same composer component.
- Empty states: centred icon, 14 px title, 12 px muted line, at most one primary button.

## Lists and rows

- Selected row: `tint-strong` fill, radius 8, inset inside its card.
- Selected state follows the shape: round avatars get an accent ring; square or rounded tiles (Saved, rail actions, icon tiles) get a `tint-strong` fill in their own radius, never a round ring drawn inside a square tile.
- Avatars: circles. A missing avatar shows initials on a token colour, never a black disc.

## Semantic type roles

Inter uses the device and app text scale in `Appearance`. Sizes and target line boxes below are logical units at default scale. Weights are Inter weights. A wrapped row grows from measured text. The line box is a minimum for layout, with native text metrics determining the fallback line box.

| Role | Size / line box | Weight | Usage |
|---|---|---|---|
| Display | 32 / 40 | 700 | First-run landmark |
| Title | 24 / 32 | 600 | Settings and auth page titles |
| Headline | 18 / 24 | 600 | Sheet title, chat header and section heading |
| Body | 16 / 24 | 400 | Messages, form text, descriptions |
| Label | 14 / 20 | 500 | Buttons, tabs, settings rows, list titles |
| Caption | 12 / 16 | 400 | Timestamps, counts and supporting metadata |

List titles can use 600 when unread. Settings section labels use sentence case. Reserve uppercase for content where case has meaning. Existing size aliases remain during migration. Preserve localisation and allow multiline labels on constrained and large-text layouts.

## Scales and state

- Space steps are 0, 2, 4, 8, 12, 16, 24, 32 and 48. Use 8 within control clusters, 12–16 inside a group, 24–32 between unrelated groups. Android touch targets are at least 48 with 8 between independent targets. Pointer layouts can use existing compact geometry.
- Use 8 for inset controls, 12 for panels, 18 for window and message bubbles, 20 for glass chrome and 24 for sheets. Keep the smaller bubble joint to express grouping.
- `Colors.background` is OLED black in dark, with neutral light page colour in light. `surface-card` groups sections. Primary/secondary/muted set reading order. Teal is action, unread and selection; purple is Shield and anonymous only. Semantic danger and success communicate outcomes. Static grey control fills are excluded. A selected radio uses the checked indicator as its primary decoration.
- Z levels are page (0), card (1), raised content (2), scrolling chrome (3), popup/toast (4), modal/sheet (5). Use `GlassSurface` and `Materials` for sampled glass. Keep the structural chat rim; use flat tint if glass effects are switched off. Scrolling rows and bubbles avoid blur and large shadows. Keep the approved composer geometry.
- Motion contract for migration is 100ms feedback, 160ms quick change, 180ms popup, 240ms sheet/navigation. Use shared ease-out for arrival and ease-in for departure when the transition needs direction. Resolve through the effective reduced-motion preference and speed multiplier. Use zero-duration final state when reduced motion is active. Keep deadlines and network timers separate from visual transitions. Avoid per-row stagger and animate opacity or short translation at meaningful transitions. Preserve focus and scroll while system insets change.
- Phone uses a single primary pane, with a bounded scroll body between fixed chrome and IME. Tablet keeps the section-card split view with touch density. Prefer about one-third of portrait width for the sidebar when the chat can still fit, and cap width in landscape. Desktop uses the same structure with compact pointer density. Apply narrow layout from remaining usable space rather than device model.

## Component inventory and migration

| Role | Shared owner | Existing sites to converge |
|---|---|---|
| Action row | `SettingsRow`, with `ToggleRow` using the same geometry | Profile action lists, Mesh settings, channel access, account sections |
| List item | Chat and person list item sharing avatar, primary, preview and metadata slots | `dm_list_item`, `channel_list_item`, `private_group_list_item`, Calls and Friends |
| Sheet | `Modal` through `ModalContainer` | Create/Join, mesh forms, contact requests, forwarding, picker, Shield PIN |
| Dialog | `Modal` compact presentation | Confirmations, message info, incoming call, device approval |
| Button family | `Button`, `HeaderButton`, `IconAction` | Profile tiles, footer actions, media toolbar, rail, call controls |
| Text field | `Input` with a composer presentation | Auth and channel identity, search, mesh invite, multiline message input |
| Tab strip | Shared scroll and tab controls | Settings phone sections, Requests, Create/Join, channel settings, Calls, search, Emoji/GIF |
| Chip | Shared compact button presentation | Status filters, media filter toggle, appearance speed, search dates |
| Empty state | `EmptyState` | Unselected conversation, no requests, calls, mesh, channel results, Saved |
| Feedback | `Toast` and `ToastOverlay` | Clipboard, forwarded, file download, call end and transient confirmations |

A persistent validation message belongs beside its input. Loading and empty states preserve the same scroll and action structure. System Back dismisses the current modal or IME first. Every control keeps its translated accessible name, selected state where applicable, and keyboard activation.
