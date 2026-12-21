// Safety rules for the screen: the AI that can drive this desktop must not be
// able to press ene's own approval cards, change its settings, or read what
// they show. Every check runs in a guard, just before the call; a guard only
// looks at a frozen copy of the arguments, so the call that runs is exactly the
// one the user approved.
//
// Two servers serve this plugin, one per desktop: cua-driver on Windows and
// X11, computer-use-linux on Wayland. Only the one this desktop runs is
// started, so a guard for the other one simply never fires.

// What cua-driver's tools do. A tool that plugin.json does not list is never
// called, and anything missing here is refused as unknown.
const CUA_DISCOVER = ["list_apps", "list_windows"]; // names and titles only
const CUA_READ = ["get_window_state", "verify_state"]; // what a window holds
const CUA_ACT = [
  "click",
  "double_click",
  "right_click",
  "drag",
  "scroll",
  "type_text",
  "press_key",
  "hotkey",
  "set_value",
];
const CUA_LAUNCH = ["launch_app"];

// What computer-use-linux's tools do. It acts on the element lists it read
// rather than on pixels, so an action must name a list this plugin saw.
const WAYLAND_DISCOVER = ["list_apps", "list_windows", "focused_window"];
const WAYLAND_READ = ["get_app_state", "get_tree_page"];
const WAYLAND_ACT = ["perform_action", "set_value"];

// Arguments that bring a window to the front. Any of them can land on ene's own
// window, which floats above every application.
const FRONT_KEYS = [
  "bring_to_front",
  "raise_window",
  "foreground",
  "to_foreground",
  "activate_window",
];

// What one play call may ask for: at most 20 steps, each of them exactly one of
// keys, click, move, look, scroll or wait, and at most 10000 ms of holding
// together. The limits are checked again in Rust, before anything is sent.
const PLAY_ARGUMENTS = {
  type: "object",
  additionalProperties: false,
  required: ["pid", "window_id"],
  properties: {
    pid: { type: "integer", description: "Process id." },
    window_id: { type: "integer", description: "Window id of it." },
    front: { type: "boolean", description: "Front it first." },
    steps: {
      type: "array",
      maxItems: 20,
      description: "Each step is one action; leave out to only look.",
      items: {
        type: "object",
        additionalProperties: false,
        minProperties: 1,
        properties: {
          keys: {
            type: "array",
            minItems: 1,
            maxItems: 4,
            items: { type: "string" },
            description: "Held together, e.g. [\"w\", \"shift\"].",
          },
          click: { type: "array", minItems: 2, maxItems: 2, items: { type: "integer" }, description: "[x, y] to press." },
          button: { type: "string", enum: ["left", "right", "middle"] },
          to: { type: "array", minItems: 2, maxItems: 2, items: { type: "integer" }, description: "[x, y] it slides to while held." },
          move: { type: "array", minItems: 2, maxItems: 2, items: { type: "integer" }, description: "[x, y] to move to." },
          look: { type: "array", minItems: 2, maxItems: 2, items: { type: "integer" }, description: "[dx, dy] the mouse turns." },
          scroll: { type: "integer", description: "Notches, negative is down." },
          wait: { type: "integer", description: "Milliseconds." },
          ms: { type: "integer", minimum: 0, maximum: 5000, description: "Hold time in ms." },
        },
      },
    },
  },
};

// The process each element list and window belongs to, learned from the
// answers to the reads, so an action can be checked against it. Only the most
// recent ones are kept: an action names what it just read.
const LIMIT = 64;
const lists = new Map(); // snapshot id -> pid
const windows = new Map(); // window id -> pid

function keep(map, key, pid) {
  map.set(key, pid);
  while (map.size > LIMIT) {
    map.delete(map.keys().next().value);
  }
}

export function start(ene) {
  // A target that is ene, one of its own processes, or nothing this plugin can
  // name is always refused: the point of the screen tools is other apps.
  const refuseTarget = (pid) => {
    if (!Number.isInteger(pid) || pid <= 0) {
      throw new Error(
        "say which app this is for: pass the pid that list_windows reported. " +
          "ene refuses a target it cannot name.",
      );
    }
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
            "ignores background input altogether (a game, a canvas) needs play " +
            "instead, which is a separate tool with its own approval.",
        );
      }
      if (FRONT_KEYS.indexOf(key) >= 0 && item !== false && item != null) {
        throw new Error(
          `"${key}" is refused: bringing a window to the front can land on ene's ` +
            "own window. Operate on it in the background instead, through the " +
            "element_token of the control you need; if there is none, ask the user " +
            "to bring that window to the front, or use play for a window that " +
            "ignores background input.",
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

  // The pids a call names, at the top or inside `target`.
  const namedPids = (args) => {
    const pids = [];
    if (args.pid !== undefined) pids.push(args.pid);
    if (args.target && typeof args.target === "object" && args.target.pid !== undefined) {
      pids.push(args.target.pid);
    }
    return pids;
  };

  // cua-driver works on whatever is in front when a tool gets no pid, which is
  // exactly what ene must not allow, so the target has to be named every time.
  const cuaTarget = (args) => {
    const named = namedPids(args);
    return named.length > 0 ? named[0] : undefined;
  };

  // Wayland's tools name an app, a window or an element list; the process is
  // the one that answered for that list.
  const waylandTarget = (args) => {
    const named = namedPids(args);
    if (named.length > 0) return named[0];
    if (args.window_id !== undefined) return windows.get(String(args.window_id));
    if (args.snapshot_id !== undefined) return lists.get(String(args.snapshot_id));
    return undefined;
  };

  ene.mcp.guard("cua", (tool, args) => {
    const call = args && typeof args === "object" ? args : {};
    refuseFront(call, 0);
    if (CUA_DISCOVER.indexOf(tool) >= 0) {
      // Listing is how the AI finds an app; naming a process must already be safe.
      for (const pid of namedPids(call)) refuseTarget(pid);
      return;
    }
    if (CUA_LAUNCH.indexOf(tool) >= 0) {
      refuseWhileAsked();
      return;
    }
    const reading = CUA_READ.indexOf(tool) >= 0;
    if (!reading && CUA_ACT.indexOf(tool) < 0) {
      throw new Error(`${tool} is not one of the screen tools this plugin offers`);
    }
    if (!reading) refuseWhileAsked();
    refuseTarget(cuaTarget(call));
  });

  ene.mcp.guard("wayland", (tool, args) => {
    const call = args && typeof args === "object" ? args : {};
    refuseFront(call, 0);
    if (WAYLAND_DISCOVER.indexOf(tool) >= 0) {
      for (const pid of namedPids(call)) refuseTarget(pid);
      return;
    }
    if (WAYLAND_READ.indexOf(tool) >= 0) {
      // A read names its app, window or list; what comes back is only usable
      // while this plugin can still say whose it is.
      refuseTarget(waylandTarget(call));
      return;
    }
    if (WAYLAND_ACT.indexOf(tool) < 0) {
      throw new Error(`${tool} is not one of the screen tools this plugin offers`);
    }
    refuseWhileAsked();
    refuseTarget(waylandTarget(call));
  });

  // A window that ignores background input — a game, a canvas, a surface the app
  // draws itself — needs the real pointer and keyboard while it is in front,
  // which cua-driver's background delivery never does. `play` is its own
  // primitive in Rust: it checks the window again before every batch of input,
  // lets go of everything it holds on any way out, and comes back with a picture,
  // so one call both acts and shows what it did.
  if (ene.desktop.play) {
    ene.tools.register({
      name: "play",
      description:
        "Drive a window that ignores background input, such as a game, with the real mouse " +
        "and keyboard while it is in front; prefer click, press_key and get_window_state for " +
        "ordinary apps. Start with front: true and no steps to see the window, then chain " +
        "steps that need no look in between: x,y are pixels of the last picture. After the " +
        "user switches away, ask before front: true again.",
      confirm: true,
      dialogue: false,
      parameters: PLAY_ARGUMENTS,
      run: (args) => {
        refuseWhileAsked();
        refuseTarget(args && typeof args === "object" ? args.pid : undefined);
        return ene.desktop.play(args);
      },
    });
  }

  // Remember which process each read answered for: the element list an action
  // names later belongs to it.
  ene.mcp.on("wayland", "result", (tool, args, result) => {
    const call = args && typeof args === "object" ? args : {};
    const named = namedPids(call)[0];
    if (named !== undefined && call.window_id !== undefined) {
      keep(windows, String(call.window_id), named);
    }
    if (named !== undefined && call.snapshot_id !== undefined) {
      keep(lists, String(call.snapshot_id), named);
    }
    remember(parseAnswer(result), named, 0);
  });
}

// The server answers with JSON as text; anything else says nothing about which
// process was read.
function parseAnswer(result) {
  if (!result || typeof result !== "object" || typeof result.text !== "string") return undefined;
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
  let pid = inherited;
  for (const key of ["pid", "app_pid", "window_pid"]) {
    if (Number.isInteger(node[key])) {
      pid = node[key];
      break;
    }
  }
  if (Number.isInteger(pid)) {
    if (node.window_id !== undefined) keep(windows, String(node.window_id), pid);
    if (node.snapshot_id !== undefined) keep(lists, String(node.snapshot_id), pid);
  }
  for (const value of Object.values(node)) remember(value, pid, depth + 1);
}
