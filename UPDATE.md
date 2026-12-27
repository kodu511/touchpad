# Touchpad update

This update adds separate actions for tapping, double-tapping, and holding each corner. It also adds media seeking, adjustable corner widths and hold times, and a preview that shows how neighboring strips move as you resize a corner.

The changes are in commit `87fd19d` on `corner-gestures`, based on Touchpad 0.4.0. See the [main README](README.md) for installation and general use.

## Set up a corner

1. Open Settings and select a corner on the touchpad preview.
2. Choose **Tap**, **Double tap**, or **Hold**, then select an action. Each gesture has its own assignment.
3. Adjust **Width** to change how far the corner extends horizontally. On the **Hold** tab, use the duration slider to set how long to keep your finger down.
4. For **Seek forward** or **Seek backward**, set the number of seconds to skip. The seek, hold, and width sliders work independently.

Drag a slider or focus it and use the arrow keys. To turn off double-tap recognition for a corner while keeping its assignment, use the toggle on the **Double tap** tab.

| Setting | Range | Default |
| --- | --- | --- |
| Corner width | 6–30 mm in 1 mm steps | 12 mm |
| Hold duration | 0.5–5 seconds in 0.1-second steps | 3 seconds |
| Media seek interval | 1–60 seconds in 1-second steps | 10 seconds when first selected |

Choose **All** to set the default actions. Select a program to override individual gestures. For example, a video player can use a different double-tap action while inheriting the single tap and hold from **All**. **Undo** removes the selected gesture's override. Corner widths, hold durations, and double-tap toggles apply across programs.

## Gesture recognition

- **Tap** normally requires one finger to lift within 250 ms and move less than 2 mm. The corner extends 12 mm inward from the top or bottom edge and uses the configured horizontal width.
- **Double tap** requires two taps in the same corner with no more than 350 ms between lifts. When a double-tap action is active, Touchpad waits for the second tap before running a single-tap action. A matching pair runs the double-tap action once.
- **Hold** fires once when the finger stays in place for the configured duration. Lifting after a completed hold does not trigger a tap. A corner with only a hold action still allows ordinary short clicks.
- **Outer-corner fix** allows less than 4 mm of movement when a corner touch starts within 2 mm of either outer edge. This accommodates the reported contact center shifting inward as more of the fingertip lands. Other taps retain the 2 mm limit.

## Preview and boundary fixes

The corner width slider replaces the plus and minus buttons. The preview now draws a wider corner as the slider increases. Expanding the top-right corner pushes the right end of the top strip inward while its left end stays fixed. Reducing the width lets the strip extend back. The other three corners follow the same rule.

The preview reserves a minimum **3 mm gap** between a corner and the adjacent horizontal strip. A wider side strip can require more space. When edge strips compete for space, the most recently resized edge takes priority in the preview. Only the affected ends of neighboring strips move.

The gap is visual. Physical slide detection still uses the configured edge widths and the direction of movement. Corner taps use the landing position and corner dimensions. The preview gap does not create a dead zone on the touchpad.

## Configuration example

In `%APPDATA%\touchpad\config.toml`, edit the existing top-level settings and `[taps]` table. Each array uses the order **top left, top right, bottom left, bottom right**.

```toml
corner_widths = [12, 24, 12, 12]
hold_tenths = [30, 5, 30, 30]
double_enabled = [true, true, true, true]

[taps]
top_right = "play-pause"
top_right_double = "seek-forward-10"
top_right_hold = "seek-backward-5"
```

This gives the top-right corner a 24 mm width. A tap toggles playback, a double tap advances 10 seconds, and a half-second hold rewinds 5 seconds. Touchpad asks the active media session to seek and limits the requested position to the start or end of the track.

Older files without the new settings use the defaults above. When an older file has `double_tap_corners = true`, Touchpad migrates the old corner assignments to double taps, including program overrides. Existing explicit double-tap assignments take precedence.

## Implementation

| Files | Changes |
| --- | --- |
| [config.rs](src/config.rs), [default.toml](src/default.toml) | Store gesture assignments, validate slider ranges, preserve program overrides, and migrate older settings. |
| [tap.rs](src/tap.rs), [app.rs](src/app.rs) | Track pending taps by corner, recognize holds, apply the outer-edge movement tolerance, and dispatch gestures using the active program's settings. |
| [actions.rs](src/actions.rs), [media.rs](src/media.rs) | Route seek actions to the media session and update the playback position indicator. |
| [settings.rs](src/settings.rs), [view.rs](src/settings/view.rs) | Add gesture tabs, duration and width controls, keyboard adjustment, and gesture-specific overrides. |
| [pad.rs](src/settings/pad.rs) | Calculate the visible corner bounds and each strip end independently, including the gap and resizing priority. |

## Verification

The Windows build passed formatting, Clippy with warnings treated as errors, and the release build using Rust 1.100.1. The test suite reported **219 passed, 0 failed, and 18 ignored**.

Tests cover all four outer corners, the 0.5-second hold threshold, gesture exclusivity, configuration migration, and one-sided preview resizing. The outer-corner tests use simulated touch reports. Physical detection at the extreme corners still needs verification on the device.
