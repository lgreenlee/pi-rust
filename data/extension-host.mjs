// First-party adapter for explicitly enabled local Pi extensions.
import { createInterface } from "node:readline";
import { registerHooks, isBuiltin } from "node:module";
import { pathToFileURL } from "node:url";

const send = process.stdout.write.bind(process.stdout);
process.stdout.write = process.stderr.write.bind(process.stderr);
const facade = "data:text/javascript;base64," + Buffer.from(/* NATIVE_EXTENSION_API */).toString("base64");
const tuiFacade = "data:text/javascript;base64," + Buffer.from(/* NATIVE_EXTENSION_TUI */).toString("base64");
const aliases = new Set(["@earendil-works/pi-ai","@earendil-works/pi-coding-agent","@mariozechner/pi-ai","@mariozechner/pi-coding-agent","typebox","@sinclair/typebox"]);
registerHooks({
  resolve(specifier, context, next) {
    if (specifier === "@earendil-works/pi-tui" || specifier === "@mariozechner/pi-tui") return {url:tuiFacade,shortCircuit:true};
    if (aliases.has(specifier)) return {url:facade, shortCircuit:true};
    if (isBuiltin(specifier) || /^(?:file:|\.\.?\/|\/)/.test(specifier)) {
      const result = next(specifier, context);
      if (result.url.startsWith("file:") && new URL(result.url).pathname.split("/").includes("node_modules"))
        throw new Error("An extension attempted to load a package from node_modules");
      return result;
    }
    throw new Error("Extensions can import Node built-ins and local files: " + specifier);
  }
});

const terminalHelpers = await import("@earendil-works/pi-tui");
const tools = new Map();
const commands = new Map();
const listeners = new Map();
const eventNames = new Set(["session_start","session_before_switch","session_before_fork","session_shutdown","before_agent_start","agent_start","agent_end",
    "agent_settled","turn_start","tool_call","tool_result","tool_execution_start","tool_execution_end"]);
let current;
let requestId;
let ticket = 0;
const dialogs = new Map();
function ui(method, args) {
  const id = ++ticket;
  const answer = new Promise(resolve => dialogs.set(id, resolve));
  send(JSON.stringify({id:requestId,ui:method,ticket:id,args})+"\n");
  return answer;
}
async function customComponent(factory, options = {}) {

  const layout = await ui("dimensions", {});
  const terminal = {columns:layout.columns, rows:layout.rows};
  let dirty = true, finished = false, result, lastInput, lastKey;
  const tui = {terminal, requestRender: () => { dirty = true; }};
  const style = (open, close) => s => open + s + close;
  const theme = {
    fg: (name,s) => (layout.colors[name]?.fg ?? "") + s + "\x1b[39m",
    bg: (name,s) => (layout.colors[name]?.bg ?? "") + s + "\x1b[49m",
    bold: style("\x1b[1m","\x1b[22m"), italic: style("\x1b[3m","\x1b[23m"),
    underline: style("\x1b[4m","\x1b[24m"), inverse: style("\x1b[7m","\x1b[27m"),
    strikethrough: style("\x1b[9m","\x1b[29m")
  };
  const keys = {matches:(input,action) => input === lastInput && (layout.bindings[action] ?? []).includes(lastKey),
                getKeys: action => layout.bindings[action] ?? []};
  let hidden = false, focused = true, bounds, lastWidth, content = [];
  const handle = {
    hide: () => { finished = true; }, setHidden: v => { hidden=!!v; dirty=true; },
    isHidden: () => hidden, focus: () => { focused=true; }, unfocus: () => { focused=false; },
    isFocused: () => focused && !hidden, getBounds: () => bounds
  };
  function dimension(value, available, fallback) {
    if (typeof value === "string" && value.endsWith("%"))
      return Math.floor(available * parseFloat(value)/100) || 0;
    return Number.isFinite(value) ? Math.floor(value) : fallback;
  }
  function overlayBounds(config) {
    const {columns,rows}=terminal;
    const margin = config.margin ?? 0;
    const edge = k => Math.max(0,typeof margin === "number" ? margin : margin[k] ?? 0);
    const maxWidth=Math.max(1,columns-edge("left")-edge("right"));
    const maxHeight=Math.max(1,rows-edge("top")-edge("bottom"));
    const width=Math.max(1,Math.min(maxWidth,Math.max(config.minWidth ?? 0,dimension(config.width,maxWidth,Math.min(80,maxWidth)))));
    if (dirty || lastWidth!==width) content=component.render(width);
    lastWidth=width;
    const height=Math.max(0,Math.min(maxHeight,content.length,dimension(config.maxHeight,maxHeight,maxHeight)));
    const anchor=config.anchor ?? "center";
    const dx=maxWidth-width, dy=maxHeight-height;
    const x=dimension(config.col,dx,anchor.includes("left") ? 0 : anchor.includes("right") ? dx : Math.floor(dx/2));
    const y=dimension(config.row,dy,anchor.includes("top") ? 0 : anchor.includes("bottom") ? dy : Math.floor(dy/2));
    const visible=!hidden && (!config.visible || config.visible(columns,rows));
    return {col:edge("left")+Math.max(0,Math.min(dx,x+(config.offsetX ?? 0))),row:edge("top")+Math.max(0,Math.min(dy,y+(config.offsetY ?? 0))),width,height:visible ? height : 0};
  }
  let component;
  try {
    component = await factory(tui,theme,keys, value => { result=value; finished=true; });
    if ("focused" in component) component.focused=true;
    if (options.overlay) options.onHandle?.(handle);
    while (!finished) {
      let lines;
      if (options.overlay) {
        const config=typeof options.overlayOptions === "function" ? options.overlayOptions() : options.overlayOptions ?? {};
        const previous=lastWidth;
        bounds=overlayBounds(config);
        if (dirty || previous!==lastWidth) lines=content;
      } else if (dirty) lines=component.render(terminal.columns);
      dirty=false;
      const update=await ui("custom_frame",{lines,overlay:bounds});
      if (update.closed) break;
      if (terminal.columns!==update.columns || terminal.rows!==update.rows) {
        terminal.columns=update.columns; terminal.rows=update.rows;
        component.invalidate?.(); dirty=true;
      }
      if (update.input && focused && !hidden) {
        lastInput=update.input; lastKey=update.key;
        terminalHelpers.recordKey(lastInput,lastKey);
        component.handleInput?.(lastInput); dirty=true;
      }
    }
    return result;
  } finally {
    try { component?.dispose?.(); } finally { await ui("custom_end",{}); }
  }
}
function context(data) {
  return {
    cwd: data.cwd, model: data.model, hasUI: data.hasUI, mode: data.mode,
    isIdle: () => !data.isStreaming,
    getSystemPrompt: () => data.systemPrompt,
    sessionManager: {
      getSessionId: () => data.sessionId, getSessionFile: () => data.sessionFile,
      getCwd: () => data.cwd, getEntries: () => data.entries, getLeafId: () => data.leafId,
      getEntry: id => data.entries.find(e => e.id === id),
      getBranch: () => data.branch
    },
    ui: {
      custom: async (factory,options) => data.mode === "tui" ? customComponent(factory,options) : undefined,
      notify: (message,type="info") => data.hasUI ? void ui("notify",{message,type}) : process.stderr.write(String(message)+"\n"),
      select: async (title,options,dialog={}) => data.hasUI ? (await ui("select",{title,options,timeout:dialog.timeout})) ?? undefined : undefined,
      confirm: async (title,message,dialog={}) => data.hasUI && (await ui("confirm",{title,message,timeout:dialog.timeout})) === true,
      input: async (title,placeholder,dialog={}) => data.hasUI ? (await ui("input",{title,placeholder,timeout:dialog.timeout})) ?? undefined : undefined,
      editor: async (title,prefill) => data.hasUI ? (await ui("editor",{title,prefill})) ?? undefined : undefined,
      setStatus: (key,text) => { if (data.hasUI) void ui("status",{key,text}); },
      setWidget: (key,lines,options={}) => {
        if (data.mode === "rpc" && lines !== undefined && !Array.isArray(lines)) return;
        if (lines !== undefined && !Array.isArray(lines)) throw new Error("This terminal accepts text-array widgets");
        if (data.hasUI) void ui("widget",{key,lines,placement:options.placement});
      },
      setEditorText: text => { if (data.hasUI) void ui("setEditorText",{text}); },
      setTitle: title => { if (data.hasUI) void ui("title",{title}); }
    }
  };
}
function api(path) {
  return {
    on(name, cb) {
      if (!eventNames.has(name)) throw new Error("Unsupported extension event: " + name);
      if (typeof cb !== "function") throw new Error("Expected event listener for " + name);
      if (!listeners.has(name)) listeners.set(name, new Set());
      const group = listeners.get(name);
      group.add(cb);
      return () => group.delete(cb);
    },
    registerCommand(name, command) {
      if (commands.has(name)) throw new Error("Duplicate extension command: " + name);
      commands.set(name, {...command, path});
    },
    registerTool(tool) {
      if (!tool.name || !tool.parameters || typeof tool.execute !== "function")
        throw new Error("Invalid extension tool");
      if (tools.has(tool.name)) throw new Error("Duplicate extension tool: " + tool.name);
      tools.set(tool.name, tool);
    },
    getActiveTools: () => current?.tools ?? [],
    getThinkingLevel: () => current?.thinkingLevel
  };
}
async function handle(req) {
  if (req.op === "load") {
    for (const path of req.paths) {
      try {
        const mod = await import(pathToFileURL(path).href);
        await mod.default(api(path));
      } catch (error) {
        throw new Error(path + ": " + error.message);
      }
    }
    return {
      tools: [...tools.values()].map(t => ({type:"function", function:{name:t.name,description:t.description,parameters:t.parameters}})),
      commands: [...commands].map(([name,c]) => ({name,description:c.description,source:"extension",sourceInfo:{path:c.path,source:"local",origin:"top-level"}})),
      events: [...listeners.keys()]
    };
  }
  current = req.context;
  const ctx = context(current);
  if (req.op === "tool") return await tools.get(req.name).execute(req.callId,req.args,new AbortController().signal,undefined,ctx);
  if (req.op === "command") return await commands.get(req.name).handler(req.args,ctx);
  if (req.op === "event") {
    let result;
    for (const fn of listeners.get(req.event.type) ?? []) {
      const value = await fn(req.event,ctx);
      if (!value) continue;
      result = {...result, ...value};
      if (req.event.type === "before_agent_start" && value.systemPrompt !== undefined)
        req.event.systemPrompt = value.systemPrompt;
      if (req.event.type === "tool_result") {
        for (const key of ["content","details","isError"])
          if (value[key] !== undefined) req.event[key] = value[key];
      }
      if (value.block || value.cancel || value.action === "handled") break;
    }
    if (req.event.type === "tool_call") return {...result, input: req.event.input};
    return result;
  }
  throw new Error("Unknown extension host operation");
}
// A handler can wait for a dialog while the input loop receives its reply.
let work = Promise.resolve();
for await (const line of createInterface({ input: process.stdin, terminal: false })) {
  const msg = JSON.parse(line);
  if (msg.uiReply !== undefined) {
    dialogs.get(msg.uiReply)?.(msg.result);
    dialogs.delete(msg.uiReply);
    continue;
  }
  work = work.then(async () => {
    requestId=msg.id;
    try { send(JSON.stringify({id:msg.id,result:await handle(msg) ?? null})+"\n"); }
    catch (e) { send(JSON.stringify({id:msg.id,error:String(e?.message ?? e)})+"\n"); }
  });
}
await work;
