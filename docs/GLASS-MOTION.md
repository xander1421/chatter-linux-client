# Glass motion in Chatter

The interaction starts at its trigger. Keep that point fixed while the outline changes shape. Let the user reverse a transition in flight. When a second surface covers the first, give the covered controls less visual emphasis and keep the conversation legible.

## Find every motion site

From the client checkout, run the [source inventory](../scripts/glass-motion-inventory.py). It needs only Python 3.

```sh
python3 scripts/glass-motion-inventory.py --summary
python3 scripts/glass-motion-inventory.py
python3 scripts/glass-motion-inventory.py | grep -E 'create_menu|glass_surface|popup_surface'
```

The 13 December 2026 scan covered 231 files under `ui/`. **272 animation blocks in 90 files** break down into 98 in components, 58 in modals, 50 in chat, 20 in sidebar, 16 in calls, 10 in anonymous mode, 9 in pages, 6 at the app level and 5 in settings. Paths below start at `ui/` unless stated otherwise. Rerun the scan after changing a component.

| Inventory record | Count | How to read it |
|---|---:|---|
| `animate` | 272 | One declaration, including multiline duration and easing. Multiple properties can describe one interaction. |
| `timer` | 57 | Source and interval. Includes deadlines, focus and input timers so the review can distinguish them from motion. |
| `tick` | 4 | Two continuous effects and two double-tap timing reads in `chat/chat_header.slint:405`, `chat/message_item.slint:714` and `components/image_viewer.slint:383–390`. |
| `inherits`, `surface` | 19, 77 | Derived types and construction sites with their inheritance chains. Follow each chain to the shared entrance timer at `components/glass_surface.slint:154–173`. Count a declaration once even if many items instantiate it. |
| `driver`, `motion` | 6, 24 | Instances of press/depth drivers and references to `GlassMotion` functions or tokens. These can overlap animation records. |

The scan indexes source declarations, including optional features and hidden surfaces. A lexical scan cannot determine runtime instance counts, frame cost or whether an animated item is visible. Rust and native-platform animation code are outside this inventory.

## Choose and tune a primitive

The [shared motion functions](../ui/components/glass_motion.slint) take a continuous phase `t` from 0 to 1. Use the same phase on return. Keep alpha, focus, layout and interactive bounds separate from visual recoil.

| Need | Primitive and inputs | Source |
|---|---|---|
| One entry and exit clock | `GlassSurface.shown` targets `open-progress`. Nonzero `enter-distance` enables timed travel. A positive offset places a popup below its trigger, a negative one above. `entrance-offset` decays to zero. A newly mounted open surface arms a one-shot timer. Changing `shown` stops the timer and reverses the current phase. | `components/glass_surface.slint:148–174` |
| Grow a popup around a press | Set `pivot-x` in card-local units. Bind the instance transform to `anchor-x/y` and `zoom-x/y`. Tune `seed-size` (8 px by default) and `recoil` (1 by default). `spread` and `reach` project the same clock across X and Y. Set recoil to 0 for monotone travel. Zero distance leaves the surface at its resting shape. | `components/popup_surface.slint:8–31` |
| Stretch and recover | `project(t, recoil)` is a polynomial with a flat endpoint. Its value can exceed 1. Use that excess for a visual transform. `strain(t)` peaks halfway through travel. `corner(rest, seed, t)` evolves the radius from the initial shape to the final panel. | `components/glass_motion.slint:7–22` |
| Reveal related actions | `reveal(t, index)` offsets the label phase within the card clock. Use indices 0–2 for compact groups, starting with the action closest to the trigger. Keep scrolling lists outside this sequence. | `components/glass_motion.slint:24–27`, `sidebar/create_menu.slint:78–107` |
| Resist a pull | `resistance(pull)` preserves the sign, progressively limiting travel toward 32 logical pixels. Apply it to upward overdrag. Downward dismissal and the full-screen back swipe follow the finger. | `components/glass_motion.slint:29–31`, `components/modal_container.slint:224–257,321–350` |
| Press and release | Bind `GlassPress.pressed` to an enabled control. Apply `scale-x/y` to artwork inside its stationary target. Default compression is 0.085 vertically and 40% of that horizontally. `pressure` can drive optical curvature. | `components/glass_motion.slint:34–48`, `components/compose_fab.slint:15–27` |
| Indicate depth | Bind `GlassDepth.covered` to the covering layer, then apply `scale` and `retreat` to the covered instance. Default scale settles at 94.5% with 5 px retreat. This is projected depth. Draw order and input ownership still belong to the host. | `components/glass_motion.slint:50–64`, `app_bottom_chrome.slint:93–100` |

At 1×, `Materials` supplies 100 ms feedback, 160 ms quick changes, 180 ms menu travel and 240 ms standard or sheet travel. The new popup defaults use `GlassMotion.expand` (360 ms) and `retract` (about 221 ms). The older [design language](design-language.md) line 69 describes the baseline timings. `spring` and `glide` alias `settle`. `release` adds recoil. See `theme/materials.slint:78–91` and `components/glass_motion.slint:7–14`.

Settings exposes 0.5×, 1×, 2×, 4× and 8×. Shared durations already divide by the selected speed. System or user reduced motion makes them zero. Keep functional deadlines independent. The glass-effects preference controls optics separately (`settings/appearance_settings.slint:168–189`, `theme/appearance.slint:26–40`, `components/glass_surface.slint:68–78`).

### Wire an anchored popup

Use this pattern inside a retained overlay with `show`, `above`, `card-x`, `card-y` and `trigger-x` in its local coordinates. Compute and clamp the card's resting geometry in the host. The reference implementation is `chat/message_context_menu.slint:290–304,335–394`.

```slint
visible: root.show || card.open-progress > 0;
Rectangle { background: Materials.scrim; opacity: card.open-progress; }
card := PopupSurface {
    shown: root.show;
    enter-distance: root.above ? -Spacing.sm : Spacing.sm;
    x: root.card-x;
    y: root.card-y - self.entrance-offset;
    pivot-x: root.trigger-x - self.x;
    transform-origin: { x: self.anchor-x, y: self.anchor-y };
    transform-scale-x: self.zoom-x;
    transform-scale-y: self.zoom-y;
    // Supply the card size and actions here.
}
```

Keep the sampling surface opaque as a layer. Fade the scrim or content separately so the backdrop stays available. Disable actions at logical close and keep the shell alive until progress reaches zero. The modal host retains one outgoing surface for the sheet duration plus 40 ms, except with reduced motion. Check that any custom exit fits that lifetime (`app_modal_transitions.slint:11–43`, `app_secondary_modals.slint:43–45,300–316`).

### Group adjacent shapes and control the layers

The composer uses a single `GlassGroup` for a panel plus one or two circular controls. `panel-top` extends sampling above the panel. The two X centers, common Y and radius use coordinates in that extended rectangle. A zero trailing X omits the second control. `join-distance` sets the smooth union width. The composer limits this to 6 px or half the extension, whichever is smaller. This geometry is specific to the panel and controls. Independent popups still sample separately (`chat/message_composer.slint:486–523`, `components/glass_surface.slint:10–19,76–104`).

Keep `show-edge` enabled for the group. Skia selects the group mask for positive refraction and a panel top inside the sampled bounds. Tint is applied inside the mask. Test flat mode and the gap between the circles separately. For the flat fallback see `chat/message_composer.slint:589,767`. For the renderer see `vendor/i-slint-renderer-skia/itemrenderer.rs:1193–1231` and `vendor/i-slint-renderer-skia/backdrop.rs:78–95,153–156` in the client checkout.

Use material level 0–1 for small lenses, 2 for regular, 3 for thick and 4 for header diffusion. Blur values are 8, 14, 23 and 28 logical pixels. Levels 3–5 of **elevation** instead control shadow treatment. Curvature selects seven refraction steps. The 32-entry filter cache also keys geometry, so changing radius or size can still cause misses (`theme/materials.slint:66–77`, `components/glass_surface.slint:39–64,89–98`, `vendor/i-slint-renderer-skia/backdrop.rs:249–289,405–413`).

## Motion map and remaining work

**Shared** means the source uses the new motion primitives. **Local** means the surface still owns a separate interaction. **Pending** identifies a gap. These are code findings, independent of phone performance.

| Surface or event | Behavior and ownership | Implementation |
|---|---|---|
| Create button and menu | Shared. Press compresses the button. Compact mode grows from its bounds, desktop from the header. The three actions reveal from the nearest edge and recede in reverse. | `components/compose_fab.slint:15–27`, `sidebar/create_menu.slint:45–111`, `app_secondary_modals.slint:300–316` |
| Header menu, message actions, reaction picker | Shared. Preserve the X pivot when clamped and flip to the available side. The shell retracts. Rows hide immediately on logical close so keyboard and accessible actions leave with focus. | `chat/chat_header_menu.slint:43–75`, `chat/message_context_menu.slint:290–304,335–394`, `chat/reaction_picker.slint:55–101` |
| Sidebar row and section menus | Pending. Both use a short Y offset and hide immediately. Retain the shell, bind its anchor and zoom, disable row actions on close, then verify the lifted row stays aligned while scrolling. | `sidebar/section_context_menu.slint:160–191,466–474,511–520`, `app_top_overlays.slint:445–497` |
| Search field and results | Shared for field-to-palette expansion. Bounded layout and projected vertical stretch. Local tab selection. Date, people and conversation filters share a bottom-anchored spring. Only the scrim fades. Their contents hide on dismissal so the shell retracts empty. Preserve the separate Android focus retry. | `components/unified_search.slint:342–365,454–480,506–527,678–679,1140–1146,1296–1302` |
| Bottom dock, selected tab and switch | Shared pressure on tab and track. Separate head and tail travel stretch the selected tab. The switch uses strain and a fixed hit target. Exercise both Mesh tab counts. | `components/mobile_bottom_nav.slint:65,185–217`, `components/toggle.slint:22–48,73–93` |
| Covered navigation | Shared depth on the visible bottom bar for modal, search and menu coverage. Pending broader stack treatment. The boolean driver has one covered state and no additional step for a second modal. | `app.slint:631–639,1010–1016`, `app_bottom_chrome.slint:93–100`, `components/glass_motion.slint:52–64` |
| Dialog, bottom sheet and full page | Shared projection and corner functions. Sheet drag resists upward pull. Full-screen back swipe retains direct control. The shell uses its own page progress and mounting timer. | `components/modal_container.slint:51–91,164–207,221–257,321–350` |
| Composer, reply, attachment and recording controls | Shared material group. Local damped lift carries velocity across edits, keeps input geometry bounded and stops at rest. Keep the native text field mounted. Reply, attachment and recording reveals have separate clocks. | `chat/message_composer.slint:54,176–242,486–523` |
| Keyboard, emoji and GIF drawer | Local. Height follows the keyboard handover. Return immediately to a live backdrop on reopen. Keep grid reveal inside the drawer shell. | `chat/chat_layout.slint:179–183,819–850`, `components/emoji_picker.slint:28–40,324–341`, `components/gif_picker.slint:74–81,195–222` |
| App routes, chat push, thread and settings | Local. Match outgoing and incoming views, follow the edge swipe and avoid a second gesture clock. Keep the desktop sidebar width transition separate. | `app_view_transition.slint:21–35`, `app.slint:306–315`, `chat/thread_panel.slint:37–60,172–183`, `settings/settings_screen.slint:160,627`, `sidebar/sidebar.slint:500` |
| Message arrival, selection, reply swipe, delivery and typing | Local. Preserve content readability. Animate the changed item or status only. Keep recycled rows free of sampled glass. | `chat/message_item.slint:178,209–230,452,621–628,714`, `chat/message_footer.slint:300–314`, `chat/chat_header.slint:405`, `chat/selection_bar.slint:57–60` |
| Press, focus and validation | Shared on the header button and FAB. Local feedback on icon actions, standard buttons, text inputs, checkboxes, settings and modal rows. Prefer pressure on optical artwork and plain color or focus changes on repeated rows. | `components/header_button.slint:87–94`, `components/icon_action.slint:47–66`, `components/button.slint:93–109`, `components/input.slint:75–109`, `components/checkbox.slint:13–50`, `components/settings_row.slint:37–64`, `modals/channel_members.slint:347–349` |
| Hints, autocomplete, toast, connectivity and updates | Local. Preserve swipe dismissal and message lifetimes. Check whole-surface opacity before moving hints or toasts onto the anchored pattern. | `components/tooltip.slint:42–49`, `components/mention_autocomplete.slint:30–55`, `components/toast.slint:29–38`, `main_status_notices.slint:37–84`, `components/connection_banner.slint:99`, `sidebar/update_banner.slint:22–27` |
| Calls, media and playback | Local. Follow tile geometry, call controls, thumbnail expansion, paging and dismissal. Keep media scrubbing and actual playback time independent from animation speed. | `calls/active_call_view.slint:75–84`, `calls/call_controls.slint:29`, `calls/device_picker.slint:119`, `calls/incoming_call_modal.slint:29`, `components/image_viewer.slint:103–118,173–194,436`, `components/video_player.slint:30–31,215`, `chat/audio_player.slint:50` |
| Shield, Mesh, registration, recovery and loading | Local. Use motion to show state changes. Stop nonessential continuous effects under reduced motion. Keep deadlines and access decisions separate. | `anon_mode/shield_onboarding.slint:33–75`, `components/offline_mesh_notice.slint:43`, `pages/register.slint:196–197`, `pages/account_recovery.slint:30,267`, `pages/loading.slint:33–36`, `components/skeleton.slint:33–36`, `components/button.slint:172–174` |

## Keep rendering costs bounded

* Animate optical parameters independently of the blur and color graph. The renderer reuses its graph when bounds, blur, saturation and brightness match, while sampling fresh pixels. It retains at most 32 variants per thread (`vendor/i-slint-renderer-skia/backdrop.rs:11–26,267–371`).
* Put a rectangular clip around groups of fading labels when they stay inside the group. Leave the outer shadows and lens outside the clip. Create does this in `sidebar/create_menu.slint:75–81`. The renderer otherwise uses the inherited clip for each opacity layer (`vendor/i-slint-renderer-skia/itemrenderer.rs:1311–1332`).
* Align a resting panel to physical pixels. Preserve fractional travel during motion. The CPU path uses an inexpensive center and four optical edges only for sufficiently large, pixel-aligned panels. Small, grouped, moving off-grid and GPU surfaces keep the unified shader. A fractional crop can leave a seam. See `vendor/i-slint-renderer-skia/itemrenderer.rs:1198–1224` and `backdrop.rs:443–480,560–628`.

## Verify a change

1. Check opening, interrupted close, immediate reopen, final position and reduced motion. Use the mock-time test in `crates/chatter-ui/tests/ui_glass_motion.rs:38` and the overlay fixtures in `ui_liquid_messages.rs:95`, `ui_liquid_chat_chrome.rs:99` and `ui_liquid_overlays.rs:127` beside it.
2. On each phone check light and dark, glass on and off, slow and fast playback of the animation, an open keyboard and a clamped anchor. Inspect the initial, middle and last frames in both directions. Confirm no transparent rectangle fills the composer gap, no isolated first frame and no action after logical close.
3. Compare the same scene with and without the change, recording actual refresh rate, cold first frame, warm frame p50/p95 and missed refreshes. Count backdrop visits in a separate diagnostic run (`vendor/i-slint-renderer-skia/itemrenderer.rs:1170–1192,1242–1249`). A source inventory or a software snapshot cannot establish GPU speed or optical parity.
