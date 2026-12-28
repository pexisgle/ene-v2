---
name: ene-desktop
description: Strawberry Milk Capsule official desktop companion UI for GPUI
world: grounded-milk
---

# Design system: ene-desktop

> **Status: not implemented yet (target design).** `apps/ene-desktop` does not exist yet; the current desktop is `apps/ene-client`.

`ene-desktop` (`apps/ene-desktop`) is the official desktop client (`Presence` + bundled local `Node` capabilities such as workspace and optional screen control): a warm strawberry-milk cutout that floats over whatever is on the desktop, and a plain settings window behind it. People talk in the first and rarely open the second.

> Note: `ene-desktop` separates its **everyday companion surface** (the avatar and floating pod) from its **settings and management window**. The pod stays minimal, immersive, conversation-first, and free of mechanical logs or intrusive approval popups; the settings window works out of the box with sensible defaults while giving straightforward, unhidden access to memories, mind/growth state, skills, active work/schedules, approval policies, and plugins via `/v1/*` and `/v1/plugins/{id}/*`.

Three files hold what everything here is made of. Nothing else names a colour, a font or an icon file.

| File | What it decides |
| --- | --- |
| `apps/ene-desktop/src/ui/theme.json` | The colours and the two corner radii, as a theme of `gpui::component` |
| `apps/ene-desktop/src/ui/icons.rs` | The vector icons that ship in the program |
| `apps/ene-desktop/src/ui.rs` | How the theme is applied, and the small parts every window shares |

## Principles

- **Use the component as it is.** Buttons, fields, pickers, dialogs, menus and notifications come from `gpui::component` and take their looks from the theme. A screen says which component and which variant, not which colour. Change the theme when a component looks wrong everywhere.
- **Say the state in a word.** A colour never stands alone. A dot or a pill comes with a word such as `接続中`, `確認待ち` or `無効`.
- **Name what a control acts on.** Assistive tools read out `対話: 割り当てる`, not nine times `割り当てる`.
- **Say why, where it was asked.** What the host or this device refuses is explained in the window the person used, in the language of the interface, next to what they did.
- **Keep the pod immersive, and the settings window honest.** Internal tables, memory lists, tool execution trees and raw telemetry never appear on the floating pod—there, the companion tells about its progress and troubles in its own words. When the person opens the settings window, however, do not hide controls or state out of overprotection: keep defaults ready out of the box, and let people inspect or adjust memories, mind/growth, skills, running work, schedules, policies and plugins plainly.
- **Keep the words out of the code.** Every fixed text comes from one table per language, looked up by name. Japanese ships first; English must need only a second table, so leave room for longer lines and never build a sentence from pieces. The Japanese texts in this file are the Japanese table's.
- **Never lose what was typed.** A form closes only when it was saved. A message that could not be sent comes back to the field.

## Colours

The palette pairs milk white and strawberry washes with berry rose for the one thing to do next, and cocoa ink for text. `theme.json` has the values.

| Theme colour | Used for |
| --- | --- |
| `background`, `popover` | Milk white, under everything that is read |
| `muted`, `sidebar`, `title_bar` | Blush wash, for the companion's side of the history, details and window chrome |
| `primary` | Berry, for the one main action, the name tag of the pod and the focused field |
| `accent`, `secondary` | Berry tints, for hovered and chosen things |
| `success`, `warning`, `danger`, `info` | States and risks. They are dark enough to be read as text on milk white |
| `foreground`, `muted.foreground` | Cocoa for text, plum for what is secondary |

Text keeps a contrast of at least 4.5:1 against what it stands on. Greys are not used.

The font is the one the system uses for its own interface, so Japanese looks as it does in every other window. Weight and three sizes carry the hierarchy.

## The pod

The pod is a fixed dock at the bottom right until the person drags it elsewhere by its name tag. The field stays at the bottom and never moves while someone types. Everything else opens above it: a notice, what is missing, an approval, the files that go along, the last words, the history.

- **Name tag.** The companion's name and what is most urgent, in one of ten words: `接続中`, `未接続`, `確認待ち`, `初期設定`, `別端末へ移動中`, `発話中`, `送信中`, `返答を考え中`, `音声入力中`, `待機中`.
- **Elsewhere.** While the companion is on another device (`別端末へ移動中`), the avatar and the bubble are gone and a `呼び戻す` button takes the place of the field. Pressing it calls the companion back; reconnecting alone never does. What was typed is kept and comes back with the field, and the history can still be read.
- **Field.** One capsule with the microphone, the text and the send button. The microphone is held to talk, or mutes while listening is automatic. What is heard appears where text is typed, so it is never mistaken for something that was sent.
- **Menu.** One menu for switching companions, listening, reading aloud, the size and place of the avatar, the history and the settings.
- **Bubble.** On Windows the words stand beside the avatar's head, on the side with room, with the corner towards the head cut sharper. The bubble never takes the focus. It stays as long as it takes to read it, and a click closes it for the rest of that reply. Elsewhere the pod shows the words itself.

The window is as large as the pod may ever get, transparent, and only there where something is drawn. Clicks beside it reach what is behind.

### Conversation

- The companion's words are Markdown: they can be selected, links open in the browser, and remote images are never fetched. What the person wrote stays plain text.
- Each companion resides on at most one `Presence` at a time (calling it elsewhere moves it there and leaves the pod in `別端末へ移動中`, with one button to call it back). History loads a page at a time from the newest, supporting both a companion's single continuous timeline and a side-by-side user view when conversations ran in parallel across devices. `以前の会話を表示` asks for the page before.

### Approvals (shown only when genuine human confirmation is needed)

- In the default `自動` mode, fast static rules, the configurable Auto decision model (`decision` / `approval.decision`), and companion conversation context absorb routine work quietly without opening a card. A card appears only for genuinely irreversible external actions (such as sending mail or making a purchase) that need the person's own word (which can also be answered aloud or in text).
- `今回だけ承認` is the only filled button. `やめる` is an outline in the danger colour. Broad scoped permission (folder, command prefix, app, or MCP server for this work) sits between them when offered.
- `次回から常に許可` stands apart on its own line with the broad scope it covers.
- What the call would do may scroll. The answers never leave the window.

## The settings window

One sidebar with two groups, `ホスト` and `この端末`, because the first changes what every device sees. A page is one line about its purpose and groups of rows.

- A row has its name on the left and its control on the right. A change of a switch, a picker or a slider counts at once.
- Something with several answers, such as a connection or a companion, is a row that opens a sheet over the page. The sheet has `キャンセル` and `保存`, and shows a refusal inside.
- The fields a model, a voice or a plugin declares are drawn from that declaration. The interface knows no provider and no engine by name.
- The most frequent action of a row is visible, and the button to add something stands with the list it adds to. What cannot be undone asks first, names what is affected and marks its button as dangerous.

## Avoid

- Emoji or text symbols (`✓`, `✕`, `●`) instead of an icon.
- Kickers and slogans above headings.
- Cards inside cards, and shadows inside the settings window.
- Colours, sizes or styles written into a screen where the theme or a component already decides them.
