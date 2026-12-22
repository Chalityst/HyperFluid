# HyperFluid UI: build specification

One Android app, `com.hyperfluid.shell` (Java, framework APIs only), is the HOME activity in both modes. Android's freeform windowing supplies the app windows. `mockup.html` shows the target; `icons/` holds the artwork. In the mockup 1 CSS px = 1 dp.

**Idea: the waterline.** The wallpaper has one line where light water turns deep. Above it is what you read (date, clock, next event, notifications); below it is what you touch (icons, search, controls). Shapes are HyperFluid's own: a plate with three round corners and one tight one, and flat wave bands. No blur, no translucency over moving content.

Marks used below: **[V]** checked in the emulator image on disk (strings, files, signatures; nothing was run). **[T]** from knowledge of AOSP 14, test on the device before relying on it.

## 1. What the image allows

- [V] `UE1A.230829.036.A1`, API 34, `userdebug`, `test-keys`. `framework-res`, SystemUI and Shell all carry certificate SHA-256 `c8a2e9bc...192ab8`: AOSP's published platform test key.
- So the shell can be signed with that key (`platform.pk8`, `platform.x509.pem` in AOSP `build/make/target/product/security`) and hold `signature` permissions. The key is public: fine for this emulator image, never for a real device.
- [T] Platform-signed apps are exempt from hidden-API blocking. Hidden calls below still need stubs or reflection to compile against a plain `android.jar`.
- [V] `ro.control_privapp_permissions=enforce`. Install to **`/system/app/HyperFluidShell/`**, not `priv-app`; [T] the allowlist applies only to `priv-app`, and the signature alone grants what we need.
- Do **not** set `android:sharedUserId="android.uid.system"`. A crash or leak should stay in our own process.
- [V] No `android.software.freeform_window_management` feature file is present, so freeform must be turned on (section 6).
- [V] SystemUI contains `CaptionWindowDecorViewModel`, layout `caption_window_decor`, dimen `freeform_decor_caption_height` and drawables `decor_{back,minimize,maximize,close}_button_dark`. The caption is drawn by SystemUI, not by us.
- [V] All 11 apps exist: Dialer, messaging, Browser2, Camera2, Settings, DocumentsUI, Calendar, DeskClock, Contacts, Gallery2, Music. Never hard-code the list; read it from `LauncherApps`.
- Keep Launcher3QuickStep installed. [T] SystemUI uses it for Recents. We only take over the HOME role.

Access column used below: **O** = ordinary app; **G** = ordinary, but the user (or our setup) must grant it; **P** = platform-signed; **I** = change to the image or the emulator.

## 2. Tokens

### Colour

| Token | Light | Dark | Use |
|---|---|---|---|
| ground | #E7EDEA | #0B1211 | Page behind cards |
| surface | #F6F9F7 | #141E1C | Pop-ups, window ground |
| raised | #FFFFFF | #1D2927 | Cards, fields, focused caption |
| sunken | #DBE4E0 | #0F1716 | Control off, unfocused caption, hover on bar |
| bar | #F6F9F7 | #111A19 | Taskbar (opaque) |
| dock | #0A2C2B | #061817 | Phone dock (opaque) |
| ink / ink2 | #12211F / #4A5D59 | #E6EFEC / #9FB3AE | Text / secondary text, idle icons |
| line | #C6D3CE | #30403D | Borders, separators |
| accent / onAccent | #0B6E69 / #FFFFFF | #6CCBC2 / #062B29 | Control on, focus, links |
| tint / onTint | #CDE5E0 / #07423F | #1E4542 / #C6EDE7 | Hover, selection, active task |
| signal | #B4540A | #F2A65A | New notifications, event marks only |
| danger | #B3372B | #F08A7C | Close hover, delete only |
| glance / glance2 | #12211F / #36504B | #E6EFEC / #A5BBB5 | Text above the waterline |
| onDeep | #FFFFFF | #FFFFFF | Labels below the waterline |

Text pairs were computed at 4.7:1 or better in both themes. White on icon plates is 3.8:1 or better, and labels never sit on plates.

Wallpaper bands, top to bottom. Light: #DDE8E3 #C6DAD4 #A9C9C2 | #1F6B66 #185854 #124745 #0D3837. Dark: #101A19 #14211F #182B28 | #0F3B39 #0C302F #0A2726 #081E1E. The bar marks the waterline: 40% of the height on the phone, 56% on the desktop. Band edges are one smooth wave of 1.5 periods, amplitude 2% of the height, each band in the opposite phase to the last. Four 1 dp contour lines follow the first deep edge (white at 25, 19, 14 and 8% in light; #7FB8B0 in dark).

Icon plates: Settings #5A6F72, Files #B8721F, Browser #1F7A8C, Calendar #A83F35, Clock #17302E, Contacts #6D5580, Phone #2B7A4B, Messaging #3565A0, Gallery #A33F5C, Camera #3A424B, Music #C05528, Desktop #0B6E69, unknown #5F6F6C.

### Type (Roboto, family `sans-serif`)

| Role | Size/line sp | Weight | Tracking |
|---|---|---|---|
| Clock (phone home) | 88/88 | 300 | -0.034 em, `tnum` |
| Screen title (phone) | 40/46 | 500 | -0.0125 em |
| Panel title | 34/40 | 500 | 0 |
| Window heading | 30/36 | 500 | 0 |
| Date | 22/28 | 500 | 0 |
| Row title, search text | 16/20 | 500, 400 | 0 |
| Supporting | 15/22 | 400 | 0 |
| Body, taskbar, menu, caption | 14/20 | 400 (caption, controls 500; notification title 600) | 0 |
| Row detail | 13/18 | 400 | 0 |
| Icon label, status, time | 12/16 | 400 (status 500) | 0 |

Weights through `Typeface.create(family, weight, false)`. Sentence case everywhere. Labels: one line, ellipsis at the end. Honour the system font scale up to 1.3 without clipping: rows and tiles use minimum heights.

### Spacing, shape, depth, motion

- Spacing: 4, 8, 12, 16, 20, 24, 28. Phone card margin 12, home grid margin 16, title margin 28.
- Radii: menu row 9, taskbar button 10, window / menu / snap picker 14, field and tile 18, notification and pop-up 20, card 24, dock and control sheet 28.
- Elevation: focused window and pop-ups 12 dp, unfocused window 4 dp, everything else 0 (separated by colour). [T] SystemUI draws window shadows from `freeform_decor_shadow_{focused,unfocused}_thickness` [V names].
- Motion: phone sheets enter 200 ms, pop-ups 150 ms, `PathInterpolator(.2,0,0,1)`, 24 dp rise plus fade; exits 100 ms fade. Press scales the icon to 94%. Nothing loops. Redrawing a screen never replays its entrance. Follow `ANIMATOR_DURATION_SCALE`.
- Targets: 48 dp minimum on the phone; 36 dp minimum height on the desktop.

### Icons

- Plate on a 48 grid: `M15 0H33A15 15 0 0 1 48 15V43A5 5 0 0 1 43 48H15A15 15 0 0 1 0 33V15A15 15 0 0 1 15 0Z`, plus a 1-unit inner rim, white 16%, so dark plates stay visible on deep water. Glyphs are white, second tone white 40 to 60%.
- Known apps: our glyph, matched by component name (get the names from the image at build time). Any other `AdaptiveIconDrawable`: draw its background and foreground clipped to the plate. Legacy icon: 62% size, centred on #5F6F6C.
- Convert `icons/**/*.svg` to `VectorDrawable` (`plate`, `app/*`, `tray/*`). Tray icons: 24 grid, 1.75 stroke, round ends, tinted at run time.
- Render each app icon once to a bitmap per size and density, keep in an `LruCache`, refresh on `LauncherApps.Callback`.

## 3. Phone mode (411 x 891 dp: 1080 x 2340 at 420 dpi)

Status bar 24 dp and navigation bar 48 dp belong to Android. The home activity is edge to edge with transparent bars. Heights below are for 891 dp; place items below the waterline from the bottom up so other screens work.

### Home

| Item | Position (dp) | Behaviour |
|---|---|---|
| Date, clock, next event | x 28, date at y 64, clock at 92, event at 194 | Date opens Calendar, clock opens Clock. No event: hide the line |
| Waterline | y 356 | Wallpaper only |
| Grid | y 432, margin 16, 4 columns, row pitch 107 | Icon 56, gap 7, label 12 sp. Two rows; third row allowed if height > 940 |
| "All apps" button | y 672, height 40 (hit area 48) | Opens drawer |
| Dock | y 739, height 88, margin 16 | Four icons, no labels, `contentDescription` set |

- Swipe up or wheel down: drawer. Swipe down or wheel up: panel. Swipe thresholds 48 dp or 600 dp/s.
- Long press (500 ms): app menu with its shortcuts (max 4), App info, Remove from home; on empty space: Wallpaper, Settings, Desktop mode.
- Typing on a keyboard opens the drawer with that letter in search.
- States: first run places the default 7 + Desktop and 4 dock icons; app missing: skip its cell; app disabled: 38% alpha, tap opens App info.
- Later: drag to rearrange, folders, pages, widgets.

### All apps

- Title "Apps" and count at y 84; it scrolls away with the list (no separate toolbar). One card, 12 margin, 4 columns, alphabetical by `Collator`.
- Search field **at the bottom**, 52 high, 16 margin, 12 above the navigation bar; it rides above the keyboard with IME insets. With a hardware keyboard, focus it on open.
- Typing turns the grid into rows (icon 40, row 60). Match order: name prefix, word prefix, substring; ignore case and accents. First row is highlighted; Enter opens it. Esc clears, second Esc closes.
- Empty: "No app with that name. Check the spelling, or clear the search."

### Panel (notifications and controls)

- Title: weekday, then date and battery. Notifications scroll between title and controls: 8 gap, icon 36, title, one text line (tap the chevron for more), time. Swipe sideways dismisses, if clearable. "Clear all" shows only when something is clearable. Empty: "Nothing new".
- Control sheet pinned to the bottom: brightness, then a 2-column grid of 60 dp tiles: Internet, Bluetooth, Dark theme, Auto-rotate, Do not disturb, Desktop mode. Each shows its state in words, not colour alone.
- **Tile states:** on (accent), off (sunken), working (off colours, "Turning on", ignores taps), unavailable (dashed border, "Not available yet", not clickable). Internet stays unavailable, and there is no volume slider, until the emulator has network and sound.
- **Where it works:** first, only on our home screen. Over other apps, Android's own shade still opens. Replacing it everywhere is later work (section 7).

## 4. Desktop mode (1920 x 1080 dp: 1920 x 1080 at 160 dpi)

Usable area for windows: 1920 x 1032. For other sizes keep dp values and change density: 160 to 1200 px of height, 213 to 1600, 320 to 2160.

### Taskbar: 48 dp, full width, bottom

Left to right, 8 padding, 4 gaps, buttons 40 high:

1. Launcher button (28 mark), search button (opens the launcher with focus in search), separator.
2. Window list: 176 wide, icon 24, title. Order of opening, never re-sorted. Below 1100 dp free, shrink to 120, then to icons, then an overflow chevron.
3. Pinned apps that aren't running: 40 wide icons.
4. Right: keyboard layout, status group (network, Bluetooth, battery), date and time, bell with count in `signal`, show desktop.

| State | Look | Click |
|---|---|---|
| Active | tint fill, 20 x 3 accent bar | Minimise |
| Open | bar in `line` colour | Bring to front |
| Minimised | same, title in ink2 | Restore to its last bounds |
| Hover | sunken fill; title tooltip after 500 ms if cut off | |
| Not responding | title plus "(not responding)" | Bring to front |

Middle click opens another window if the app allows it [T]. Right click: Snap left, Snap right, Maximise, Minimise, Close, Pin or Unpin.

### Launcher: 640 x 620, 8 from the left, 8 above the bar

Search on top, focused on open; 5-column grid of 48 icons; footer with Phone mode, Settings, Power. Same search as the phone. Arrows move, Enter opens, Esc closes. Right click an app: Open, Open full screen, Pin to taskbar, Add to desktop, App info.

### Status panel: 400 wide, 8 from the right

Notifications (scrolls; the panel is at most 760 high) above the same controls as the phone, with Stay awake in place of Auto-rotate and Phone mode in place of Desktop mode.

Only one pop-up is open at a time. A click outside or Esc closes it, and the click is not passed on.

### Desktop

Icons 48 in 96-wide cells, from (20, 24), down then right. **Double click** opens in the real build (the mockup uses one click). Right click: All apps, Open Files, Change wallpaper, light/dark theme, Display settings, Switch to phone mode.

### Windows

- Caption 40 dp: Back (46 wide), icon 20 and title, then Minimise, Maximise/Restore, Close (46 each). Focused: raised fill, ink, 1 dp accent-55% border. Unfocused: sunken, ink2. Close hover: danger.
- First size: 45% x 60% of the usable area, minimum 480 x 400, offset by 48 x 40 from the last window, wrapping. Afterwards remember bounds per package. Phone-only apps (portrait-locked or not resizable): 411 x 780.
- At least 40 dp of caption must stay on screen.
- Double click on the caption: maximise or restore. Drag a maximised caption: restore and follow the pointer.
- Drag to the left or right edge (within 16 dp): half. To the top (6 dp): maximise. Show an accent 28% preview and apply on release.
- Snap picker after resting 350 ms on Maximise: halves, 2/3 + 1/3, thirds, quarters. 8 dp outer and inner gaps.

**What stock Android gives [T]:** drag, edge resize, Back / Minimise / Maximise / Close. **Not given:** title and icon in the caption, edge snapping, the snap picker, accent border. Ship in this order:
1. Stock caption. The taskbar names the window. Snapping comes from keys and the taskbar menu, which we fully control.
2. A resource overlay (RRO) `HyperFluidCaptionOverlay.apk`, platform-signed, restyling caption colours, height and four button drawables. This is a second, code-free APK: an app cannot overlay another app's resources from inside itself.
3. Title, picker and edge snapping need code in SystemUI, or our own `TaskOrganizer` in its place. Do last, if at all. Edge snapping alone can be approximated by watching task bounds with `TaskStackListener` when the button goes up.

## 5. Keyboard and mouse

**HF key** = Meta (`KEY_LEFTMETA`, 125). Windows keeps most Win-key chords for itself, so the emulator should also send Meta for **Right Ctrl**. Only offer the real Win key while HyperFluid has keyboard capture.

| Keys | Action | Mode |
|---|---|---|
| HF (tap) | Launcher / all apps | both |
| HF+D | Show desktop; again restores | desktop |
| HF+E, HF+I | Files, Settings | both |
| HF+A | Notifications and controls | both |
| HF+Left, HF+Right | Snap half; again cycles 1/2, 2/3, 1/3 | desktop |
| HF+Up, HF+Down | Maximise; restore, then minimise | desktop |
| HF+1 to 9 | nth taskbar button | desktop |
| Alt+Tab, Alt+Shift+Tab | Switch window | both |
| Alt+F4 | Close window (emulator must forward it, not quit) | desktop |
| HF+Shift+S | Screenshot | both |
| HF+Shift+D | Switch phone / desktop mode | both |
| Shift+F10 or Menu | Context menu | both |
| Esc | Close pop-up, else Back | both |

[T] Android 14 already uses some Meta chords. We see keys first through an `AccessibilityService` with `flagRequestFilterKeyEvents`; consume only the chords above.

| Input | Phone mode | Desktop mode |
|---|---|---|
| Left | Finger | Mouse primary |
| Right | Back | Mouse secondary: context menu |
| Middle | Home | Mouse tertiary |
| Wheel | Finger drag | `ACTION_SCROLL` |
| Move | Nothing | Hover, pointer icons |

**Emulator work:** desktop mode needs a second input device, a real mouse (`EV_REL`: `REL_X/Y`, `REL_WHEEL`; `BTN_LEFT/RIGHT/MIDDLE`) or an absolute one, with only one device active at a time. In apps we handle `ACTION_BUTTON_PRESS`, `setOnContextClickListener`, `ACTION_HOVER_*`, `PointerIcon`.

## 6. Switching modes

Proposed contract: the shell sets `persist.hf.ui.mode` to `phone` or `desktop`; the emulator, which already serves properties, sees the write and swaps the input device and window shape. The shell also applies:

| Step | How | Access |
|---|---|---|
| Allow freeform | `Settings.Global` `enable_freeform_support=1`, `force_resizable_activities=1` [V strings]; read at boot [T], so set once and restart | P (`WRITE_SECURE_SETTINGS`) |
| or declare it | `/system/etc/permissions/hf_freeform.xml` with the feature | I |
| New apps open in windows | `IWindowManager.setWindowingMode(display, 5)` [T], or per launch (section 7) | P |
| Taskbar on | Add the overlay window; phone mode removes it | P |
| Hide navigation bar | [T] boot property `qemu.hw.mainkeys=1`, else zero-height RRO | I / P |
| Hide status bar | RRO setting its height to 0 [T, risky]; until then keep Android's 24 dp bar and start windows below it | P |

**The screen shape is the hard part.** `setForcedDisplaySize` only scales inside the existing 1080 x 2340 buffer, so 1920 x 1080 would be a small strip.
- **First:** desktop mode is a restart, with `HF_SCREEN=1920x1080@160` and the property set. Works with what exists. Say "Restart into desktop mode?" with Restart and Cancel.
- **Next:** live switch by rotating the same buffer: 2340 x 1080 at 200 dpi = 1872 x 864 dp, very wide, no new display modes needed.
- **Later:** the emulator's composer offers a second display mode, 1920 x 1080, and switches live.

Leaving desktop mode live: move every freeform task to full screen, keep its bounds for next time, then remove the taskbar.

## 7. Which API provides each piece

| Piece | API | Access |
|---|---|---|
| Be the home app | `CATEGORY_HOME`, `singleTask`, `stateNotNeeded`; role `android.app.role.HOME`, set once with `cmd role add-role-holder` or `RoleManager.addRoleHolderAsUser` (hidden) | O / P |
| App list, changes, shortcuts | `LauncherApps.getActivityList`, `registerCallback`, `getShortcuts` (needs HOME role) | O |
| Launch | `LauncherApps.startMainActivity(component, user, sourceBounds, options)` | O |
| Launch in a window | `ActivityOptions.setLaunchBounds` (public) + `setLaunchWindowingMode(5)` (hidden) | P |
| Running windows | `ActivityTaskManager.getTasks`, `registerTaskStackListener` (hidden); `REAL_GET_TASKS`, `MANAGE_ACTIVITY_TASKS` | P |
| Fallback without the key | `UsageStatsManager`: recent apps only, no window state. Not enough for a window list | G |
| Bring to front | `ActivityManager.moveTaskToFront` (`REORDER_TASKS`) | O for own tasks, P for others |
| Move, snap, resize | `IActivityTaskManager.resizeTask` | P |
| Minimise | [T] no public call. The caption reorders the task behind home; do the same with a `WindowContainerTransaction` | P |
| Close | `IActivityTaskManager.removeTask` | P |
| Alt+Tab previews | `getTaskSnapshot` (`READ_FRAME_BUFFER`) | P, later |
| Taskbar above apps | Trial: `TYPE_APPLICATION_OVERLAY` (`SYSTEM_ALERT_WINDOW`), covers the bottom of maximised apps. Target: `TYPE_NAVIGATION_BAR_PANEL` with `LayoutParams.providedInsets`, so apps stop above it (`INTERNAL_SYSTEM_WINDOW`, `STATUS_BAR_SERVICE`) | G / P |
| Notifications | `NotificationListenerService`; grant with `NotificationManager.setNotificationListenerAccessGranted` | G / P |
| Open Android's shade | `StatusBarManager.expandNotificationsPanel` (hidden), or accessibility `GLOBAL_ACTION_NOTIFICATIONS` | P / G |
| Own panel over any app | Disable the system shade with `StatusBarManager.disable`, own overlay window and top-edge gesture | P, later |
| Global keys, Back, Recents, screenshot, power menu | `AccessibilityService`: key filter, `performGlobalAction` | G |
| Wallpaper | Draw bands to a bitmap once, `WallpaperManager.setBitmap` (`SET_WALLPAPER`); home uses `windowShowWallpaper`. Repeat on theme or size change | O |
| Dark theme | `UiModeManager.setNightModeActivated` (`MODIFY_DAY_NIGHT_MODE`) | P |
| Brightness, rotation, stay awake | `Settings.System` (`WRITE_SETTINGS`); `Settings.Global.STAY_ON_WHILE_PLUGGED_IN` | G; P |
| Do not disturb | `NotificationManager.setInterruptionFilter` | G |
| Bluetooth | `BluetoothAdapter.enable/disable` (blocked for ordinary apps since 13) | P |
| Next event | `CalendarContract.Instances` (`READ_CALENDAR`) | G |
| Battery, time | `ACTION_BATTERY_CHANGED`, `TextClock` | O |
| Caption and bar styling | RRO, `OverlayManager` | P |

Every P call goes through one class, `Sys`, that catches `SecurityException` and `NoSuchMethodException` and reports "unavailable", so the shell still runs as an ordinary app.

## 8. Drawing cheaply

- Plain `View`s with custom `onDraw`; no `SurfaceView`, no `RenderEffect`, no software layers. `GridView` / `ListView` recycle; no RecyclerView without AndroidX.
- Wallpaper is a single opaque bitmap at screen size (about 10 MB at 1080 x 2340). Opaque dock, bar and cards. At most two layers of overdraw outside pop-ups.
- The clock redraws once a minute. An idle home or desktop produces no other frames.
- Goals to measure on the emulator, not results: drawer under 16.7 ms per frame, home drawn within 300 ms of process start with icons cached on disk.

## 9. Build order

Tooling first: `javac`, `aapt2`, `d8`, `zipalign`, `apksigner`, `android.jar` 34. Only `javac` was found on this PC's path. Adding files to the image may also need the `.hfpack` file rebuilt; check.

1. **Phone home (smallest useful version).** Home, drawer, search, icon plates, wallpaper, long-press App info, light and dark. Ordinary APIs only; signed with the platform key from day one. *Done when:* it boots to our home, opens all 11 apps, Back and Home return.
2. **Desktop by restart.** `HF_SCREEN`, freeform settings, taskbar as plain overlay, launcher, window list, front / minimise / close, clock. Stock captions. *Done when:* three apps overlap and every taskbar state works.
3. **Real mouse and keys.** Emulator mouse device, right-click menus, HF key, snap by key and by menu.
4. **Panel and tray.** Notification listener, controls, the panel on home and in desktop mode.
5. **Looks and insets.** Caption RRO, `providedInsets`, hidden navigation and status bars, remembered bounds.
6. **Live switch.** Property contract, rotated wide mode, then a true 1920 x 1080 mode.

**Leave for later:** caption titles, snap picker and drag snapping (SystemUI code); own shade everywhere; lock screen; widgets, folders, rearranging; Alt+Tab previews; several desktops; themed Settings; volume and network controls (wait for the emulator); internal styling of AOSP apps.

## 10. Test first, because the plan leans on them

1. A platform-signed app in `/system/app` gets `MANAGE_ACTIVITY_TASKS` and may call hidden APIs.
2. `setLaunchWindowingMode(5)` gives a window with a stock caption at 1920 x 1080.
3. Home stays behind freeform tasks and does not hide them when clicked. If it does, desktop clicks must be handled by our overlay instead.
4. Frame time with three overlapping windows on the integrated GPU.
