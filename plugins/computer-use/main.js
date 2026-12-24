// Safety rules for the screen: the AI that can drive this desktop must not be
// able to press ene's own approval cards, change its settings, or read what
// they show. Every check runs in a guard, just before the call; a guard only
// looks at a frozen copy of the arguments, so the call that runs is exactly the
// one the user approved.
//
// Two servers serve this plugin, one per desktop: cua-driver on Windows and
// X11, computer-use-linux on Wayland. Only the one this desktop runs is
// started, so a guard for the other one simply never fires.

// What a screen tool does: whether it works on an app that is already open, and
// whether it changes something.
const LOOK = { target: false, changes: false }; // names and titles only
const LAUNCH = { target: false, changes: true };
const READ = { target: true, changes: false }; // what a window holds
const ACT = { target: true, changes: true };

// The tools of each server that plugin.json lists. One that is missing here is
// refused as unknown.
const TOOLS = {
  // cua-driver works on pixels and elements of the process it is given.
  cua: new Map([
    ["list_apps", LOOK],
    ["list_windows", LOOK],
    ["launch_app", LAUNCH],
    ["get_window_state", READ],
    ["verify_state", READ],
    ["click", ACT],
    ["double_click", ACT],
    ["right_click", ACT],
    ["drag", ACT],
    ["scroll", ACT],
    ["type_text", ACT],
    ["press_key", ACT],
    ["hotkey", ACT],
    ["set_value", ACT],
  ]),
  // computer-use-linux works on the element lists it read.
  wayland: new Map([
    ["list_apps", LOOK],
    ["list_windows", LOOK],
    ["focused_window", LOOK],
    ["get_app_state", READ],
    ["get_tree_page", READ],
    ["perform_action", ACT],
    ["set_value", ACT],
  ]),
};

// Arguments that bring a window to the front. Any of them can land on ene's own
// window, which floats above every application.
const FRONT_KEYS = [
  "bring_to_front",
  "raise_window",
  "foreground",
  "to_foreground",
  "activate_window",
];

// The process each window and element list belongs to, learned from what the
// Wayland server answered, because its tools may name either instead of a
// process. cua-driver is not listened to: without a pid it works on whatever is
// in front, so a window alone must not name its target. Only the most recent
// ones are kept: an action names what it just read.
const LIMIT = 64;
const windows = new Map(); // window id -> pid
const lists = new Map(); // snapshot id -> pid

function keep(owners, id, pid) {
  if (id === undefined || id === null) return;
  owners.set(String(id), pid);
  if (owners.size > LIMIT) owners.delete(owners.keys().next().value);
}

// Every process a call is about: the ones it names, and the owners of the window
// and of the element list it points at. They may differ, so each has to be safe.
function processes(args) {
  return [
    args.pid,
    args.target?.pid,
    windows.get(String(args.window_id)),
    lists.get(String(args.snapshot_id)),
  ].filter((pid) => pid !== undefined);
}

export function start(ene) {
  // The point of the screen tools is other apps, never ene or what it started.
  const refuseOwn = (pid) => {
    if (ene.desktop.ownsProcess(pid)) {
      throw new Error(
        "ene and the processes it started are off limits: their windows are the " +
          "approval cards, the settings and this desktop itself. Choose another app, " +
          "and if the step is inside one of ene's own windows, ask the user to do it.",
      );
    }
  };

  // Only background delivery: a call that raises or fronts a window can reach
  // ene's own window, so it is refused instead of quietly retried.
  const refuseFront = (value, depth) => {
    if (depth > 4 || value === null || typeof value !== "object") return;
    for (const [key, item] of Object.entries(value)) {
      if (key === "delivery_mode" && item === "foreground") {
        throw new Error(
          "foreground delivery is refused: it can reach ene's own window above " +
            "the target. Look in get_window_state for a control that does the same " +
            "thing (a button or menu item such as \"New tab\") and act on it by " +
            "element_token in the background; if none exists, tell the user that " +
            "window must be in front and ask them to do that step. A window that " +
            "ignores background input altogether (a game, a canvas) cannot be used.",
        );
      }
      if (FRONT_KEYS.includes(key) && item !== false && item !== null) {
        throw new Error(
          `"${key}" is refused: bringing a window to the front can land on ene's ` +
            "own window. Operate on it in the background instead, through the " +
            "element_token of the control you need; if there is none, ask the user " +
            "to do that step.",
        );
      }
      refuseFront(item, depth + 1);
    }
  };

  // While a card or the settings waits for the user, nothing changes anything:
  // the AI must not answer its own approval, and one companion waiting stops
  // every other one on this desktop too.
  const refuseWhileAsked = () => {
    if (ene.desktop.awaitingUser()) {
      throw new Error(
        "the user is answering an approval card or in the settings. Wait for " +
          "their answer, then try again; if the card stays open, tell the user " +
          "what you are waiting for.",
      );
    }
  };

  // The one check every screen tool passes just before it runs.
  const check = (tool, args) => {
    if (tool.changes) refuseWhileAsked();
    const pids = processes(args);
    const named = pids.every((pid) => Number.isInteger(pid) && pid > 0);
    if (!named || (tool.target && pids.length === 0)) {
      throw new Error(
        "say which app this is for: pass the pid that list_windows reported. " +
          "ene refuses a target it cannot name.",
      );
    }
    pids.forEach(refuseOwn);
  };

  for (const [server, tools] of Object.entries(TOOLS)) {
    ene.mcp.guard(server, (name, args) => {
      const tool = tools.get(name);
      if (!tool) {
        throw new Error(`${name} is not one of the screen tools this plugin offers`);
      }
      refuseFront(args, 0);
      check(tool, args);
    });
  }

  // An answer that names no process is about the one its call was for.
  ene.mcp.on("wayland", "result", (_tool, args, result) => {
    remember(parseAnswer(result), processes(args)[0], 0);
  });
}

// The server answers with JSON as text; anything else says nothing about which
// process was read.
function parseAnswer(result) {
  try {
    return JSON.parse(result.text);
  } catch {
    return undefined;
  }
}

// Walks an answer for element lists and windows, each with the process that
// owns it. A pid inside a node covers the nodes below it.
function remember(node, inherited, depth) {
  if (depth > 8 || node === null || typeof node !== "object") return;
  if (Array.isArray(node)) {
    for (const item of node) remember(item, inherited, depth + 1);
    return;
  }
  const pid = [node.pid, node.app_pid, node.window_pid].find(Number.isInteger) ?? inherited;
  if (pid !== undefined) {
    keep(windows, node.window_id, pid);
    keep(lists, node.snapshot_id, pid);
  }
  for (const value of Object.values(node)) remember(value, pid, depth + 1);
}
