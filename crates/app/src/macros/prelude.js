// My Edit macro object model (EmEditor-compatible names).
//
// Evaluated before every macro. Every member forwards to the native
// __host(target, name, argsJson) function, answered by the UI thread
// (crates/app/src/macros/model.rs). Member names are matched without
// regard to case, as EmEditor's COM objects do (OutputBar.writeln and
// OutputBar.Writeln both work), and an unknown member throws a clear
// error instead of silently returning undefined.
(function (g) {
  "use strict";
  var host = g.__host, sleepNative = g.__sleep, quitNative = g.__quit, comNative = g.__com;
  var args = JSON.parse(g.__argsJson || "[]");
  delete g.__host; delete g.__sleep; delete g.__quit; delete g.__com; delete g.__argsJson;

  function call(target, name, a) {
    var r = JSON.parse(host(target, name, JSON.stringify(a || [])));
    if (r.e !== undefined) throw new Error(r.e);
    return r.v;
  }
  function list(a) { return Array.prototype.slice.call(a); }

  // ---- case-insensitive, strict member lookup ----------------------------
  var nameCache = new Map();
  function names(obj) {
    var proto = Object.getPrototypeOf(obj);
    var m = nameCache.get(proto);
    if (!m) {
      m = new Map();
      for (var o = obj; o && o !== Object.prototype; o = Object.getPrototypeOf(o)) {
        Object.getOwnPropertyNames(o).forEach(function (k) {
          var l = k.toLowerCase();
          if (!m.has(l)) m.set(l, k);
        });
      }
      nameCache.set(proto, m);
    }
    return m;
  }
  function resolve(t, p) {
    if (typeof p === "symbol" || p in t) return p;
    var k = names(t).get(String(p).toLowerCase());
    return k === undefined ? null : k;
  }
  var passthrough = { then: 1, toJSON: 1, constructor: 1, valueOf: 1, toString: 1, inspect: 1 };
  function strict(obj, label) {
    return new Proxy(obj, {
      get: function (t, p, r) {
        var k = resolve(t, p);
        if (k !== null) return Reflect.get(t, k, r);
        if (passthrough[p] || String(p).charAt(0) === "_") return undefined;
        throw new Error(label + "." + String(p) + " no está disponible en My Edit");
      },
      set: function (t, p, v, r) {
        var k = resolve(t, p);
        if (k !== null) return Reflect.set(t, k, v, r);
        if (String(p).charAt(0) === "_") { t[p] = v; return true; }
        throw new Error(label + "." + String(p) + " no está disponible en My Edit");
      },
      has: function (t, p) { return resolve(t, p) !== null; }
    });
  }

  // Defines forwarding methods and properties on a prototype.
  //   methods: { Name: "hostName" }   -> call(target, hostName, [id, ...args])
  //   props:   { Name: [getHost, setHost|null] }
  function forward(proto, target, methods, props, withId) {
    Object.keys(methods).forEach(function (n) {
      var h = methods[n];
      Object.defineProperty(proto, n, {
        value: function () {
          var a = list(arguments);
          return call(target, h, withId ? [this._id].concat(a) : a);
        },
        writable: true, configurable: true
      });
    });
    Object.keys(props).forEach(function (n) {
      var gs = props[n];
      var d = { configurable: true };
      d.get = function () { return call(target, gs[0], withId ? [this._id] : []); };
      if (gs[1]) {
        d.set = function (v) { call(target, gs[1], withId ? [this._id, v] : [v]); };
      }
      Object.defineProperty(proto, n, d);
    });
  }

  // ---- Selection ----------------------------------------------------------
  function Selection(id) { this._id = id; }
  forward(Selection.prototype, "sel", {
    GetActivePointX: "GetActivePointX", GetActivePointY: "GetActivePointY",
    GetAnchorPointX: "GetAnchorPointX", GetAnchorPointY: "GetAnchorPointY",
    GetTopPointX: "GetTopPointX", GetTopPointY: "GetTopPointY",
    GetBottomPointX: "GetBottomPointX", GetBottomPointY: "GetBottomPointY",
    SetActivePoint: "SetActivePoint", SetAnchorPoint: "SetAnchorPoint",
    GetActivePos: "GetActivePos", GetAnchorPos: "GetAnchorPos",
    SetActivePos: "SetActivePos", SetAnchorPos: "SetAnchorPos",
    CharLeft: "CharLeft", CharRight: "CharRight",
    WordLeft: "WordLeft", WordRight: "WordRight",
    LineUp: "LineUp", LineDown: "LineDown",
    PageUp: "PageUp", PageDown: "PageDown",
    StartOfLine: "StartOfLine", EndOfLine: "EndOfLine",
    StartOfDocument: "StartOfDocument", EndOfDocument: "EndOfDocument",
    Find: "Find", FindRepeat: "FindRepeat", Replace: "Replace",
    NewLine: "NewLine", Tabify: "Tabify", Untabify: "Untabify",
    Indent: "Indent", UnIndent: "UnIndent",
    Copy: "Copy", Cut: "Cut", Paste: "Paste",
    SelectAll: "SelectAll", SelectLine: "SelectLine", SelectWord: "SelectWord",
    Collapse: "Collapse", Delete: "Delete", DeleteLeft: "DeleteLeft",
    DeleteRight: "Delete", Duplicate: "Duplicate"
  }, {
    Text: ["getText", "setText"],
    IsEmpty: ["IsEmpty", null],
    Mode: ["Mode", "setMode"],
    Sum: ["Sum", null],
    Count: ["Count", null]
  }, true);

  // ---- Document -----------------------------------------------------------
  function Document(id) {
    this._id = id;
    this._sel = strict(new Selection(id), "selection");
  }
  forward(Document.prototype, "doc", {
    Activate: "Activate", Close: "Close", Save: "Save", SaveAs: "SaveAs",
    Undo: "Undo", Redo: "Redo",
    BeginUndoGroup: "BeginUndoGroup", EndUndoGroup: "EndUndoGroup",
    GetLine: "GetLine", GetLines: "GetLines",
    write: "write", writeln: "writeln", Reload: "Reload"
  }, {
    Text: ["getText", "setText"],
    Lines: ["GetLines", null],
    Encoding: ["Encoding", "setEncoding"],
    Unicode: ["Unicode", null],
    FullName: ["FullName", null],
    Name: ["Name", null],
    Path: ["Path", null],
    ConfigName: ["ConfigName", "setConfigName"],
    ReadOnly: ["ReadOnly", "setReadOnly"],
    ActiveString: ["ActiveString", null],
    Saved: ["Saved", "setSaved"],
    Index: ["Index", null],
    Length: ["Length", null],
    LineEnding: ["LineEnding", null]
  }, true);
  Object.defineProperty(Document.prototype, "selection", {
    get: function () { return this._sel; }, configurable: true
  });

  var docs = new Map();
  function docObject(id) {
    if (id === null || id === undefined) return null;
    var d = docs.get(id);
    if (!d) { d = strict(new Document(id), "document"); docs.set(id, d); }
    return d;
  }

  // ---- Documents collection ------------------------------------------------
  function Documents() {}
  Documents.prototype = {
    get Count() { return call("editor", "DocumentIds", []).length; },
    get length() { return this.Count; },
    Item: function (i) {
      var ids = call("editor", "DocumentIds", []);
      var k = (typeof i === "number") ? i - 1 : -1;
      if (k < 0 || k >= ids.length) throw new Error("editor.Documents.Item: índice fuera de rango (" + i + ")");
      return docObject(ids[k]);
    }
  };
  Documents.prototype[Symbol.iterator] = function () {
    var ids = call("editor", "DocumentIds", []), i = 0;
    return { next: function () {
      return i < ids.length ? { value: docObject(ids[i++]), done: false } : { value: undefined, done: true };
    } };
  };
  var documents = strict(new Documents(), "editor.Documents");

  // ---- Editor ---------------------------------------------------------------
  function Editor() {}
  forward(Editor.prototype, "editor", {
    ExecuteCommandByID: "ExecuteCommandByID", QueryStatusByID: "QueryStatusByID",
    FindInFiles: "FindInFiles", ReplaceInFiles: "ReplaceInFiles",
    GetProfileString: "GetProfileString", WriteProfileString: "WriteProfileString",
    GetProfileInt: "GetProfileInt", WriteProfileInt: "WriteProfileInt",
    ExecutePlugin: "ExecutePlugin", RunMacro: "RunMacro", Compare: "Compare"
  }, {
    FullName: ["FullName", null],
    Version: ["Version", null],
    LangID: ["LangID", null],
    Path: ["Path", null]
  }, false);
  Object.defineProperties(Editor.prototype, {
    ActiveDocument: {
      get: function () { return docObject(call("editor", "ActiveId", [])); },
      set: function (d) { call("doc", "Activate", [d && d._id]); },
      configurable: true
    },
    Documents: { get: function () { return documents; }, configurable: true },
    NewFile: {
      value: function () { return docObject(call("editor", "NewFile", [])); },
      writable: true, configurable: true
    },
    OpenFile: {
      value: function () { return docObject(call("editor", "OpenFile", list(arguments))); },
      writable: true, configurable: true
    }
  });
  var editor = strict(new Editor(), "editor");

  // ---- OutputBar, clipboardData, shell --------------------------------------
  function OutputBar() {}
  forward(OutputBar.prototype, "out", {
    Clear: "Clear", Write: "Write", writeln: "writeln", SetFocus: "SetFocus"
  }, { Visible: ["Visible", "setVisible"] }, false);
  Object.defineProperty(OutputBar.prototype, "write", {
    value: OutputBar.prototype.Write, writable: true, configurable: true
  });

  function ClipboardData() {}
  forward(ClipboardData.prototype, "clip", {
    getData: "getData", setData: "setData", clearData: "clearData"
  }, {}, false);

  function Shell() {}
  forward(Shell.prototype, "shell", { GetEnv: "GetEnv" }, {}, false);
  var keepRunning = false;
  Object.defineProperty(Shell.prototype, "KeepRunning", {
    get: function () { return keepRunning; },
    set: function (v) { keepRunning = !!v; },
    configurable: true
  });

  // ---- COM objects (ActiveXObject, Windows only) ---------------------------
  // A handle {"$com": n} becomes a proxy: reading a member gets a property
  // (or a function when it is a method), assigning puts it.
  function comWrap(v) {
    if (v && typeof v === "object") {
      if (v.$com !== undefined) return comObject(v.$com);
      if (Array.isArray(v)) return v.map(comWrap);
    }
    return v;
  }
  function comArg(v) {
    if (v === undefined) return null;
    if ((typeof v === "object" || typeof v === "function") && v !== null && v._com !== undefined) {
      return { $com: v._com };
    }
    return v;
  }
  function com(op, h, name, a) {
    var r = JSON.parse(comNative(op, h, name, JSON.stringify(a || [])));
    if (r.e !== undefined) throw new Error(r.e);
    return comWrap(r.v);
  }
  function comObject(h) {
    var value = function () { return com("call", h, "", []); };
    var t = function () { return com("call", h, "", list(arguments).map(comArg)); };
    return new Proxy(t, {
      get: function (_, p) {
        if (p === "_com") return h;
        if (p === "toString" || p === "valueOf") return value;
        if (typeof p === "symbol" || passthrough[p]) return undefined;
        var r = com("get", h, String(p), []);
        if (r && typeof r === "object" && r.$method === true) {
          return function () { return com("call", h, String(p), list(arguments).map(comArg)); };
        }
        return r;
      },
      set: function (_, p, v) { com("put", h, String(p), [comArg(v)]); return true; },
      apply: function (_, self, a) { return com("call", h, "", list(a).map(comArg)); }
    });
  }

  function Enumerator(c) {
    this._c = c; this._i = 0;
    if (c && typeof c === "function" && c._com !== undefined) this._a = com("enum", c._com, "", []);
  }
  Enumerator.prototype = {
    atEnd: function () { return this._i >= (this._a ? this._a.length : this._c.Count); },
    moveNext: function () { this._i++; },
    moveFirst: function () { this._i = 0; },
    item: function () {
      if (this.atEnd()) return undefined;
      return this._a ? this._a[this._i] : this._c.Item(this._i + 1);
    }
  };

  function QuitSignal() {}

  // ---- globals ----------------------------------------------------------------
  function def(name, value) {
    Object.defineProperty(g, name, { value: value, writable: false, enumerable: false, configurable: false });
  }
  function accessor(name, get, set) {
    Object.defineProperty(g, name, { get: get, set: set, enumerable: false, configurable: false });
  }
  def("editor", editor);
  def("shell", strict(new Shell(), "shell"));
  def("OutputBar", strict(new OutputBar(), "OutputBar"));
  def("clipboardData", strict(new ClipboardData(), "clipboardData"));
  def("Enumerator", Enumerator);
  def("MacroArguments", Object.freeze(args.slice()));
  accessor("document", function () { return editor.ActiveDocument; }, function () {
    throw new Error("document es de solo lectura; usa editor.ActiveDocument = ...");
  });
  var redraw = true, interval = 0;
  accessor("Redraw", function () { return redraw; }, function (v) { redraw = !!v; });
  accessor("Interval", function () { return interval; }, function (v) { interval = +v || 0; });
  accessor("status", function () { return call("ui", "getStatus", []); },
    function (v) { call("ui", "setStatus", [String(v)]); });
  g.Window = g;
  g.window = g;
  def("alert", function (s) { call("ui", "alert", [s === undefined ? "" : String(s)]); });
  def("confirm", function (s, title) {
    return !!call("ui", "confirm", [s === undefined ? "" : String(s), title === undefined ? "" : String(title)]);
  });
  def("prompt", function (s, d) {
    return call("ui", "prompt", [s === undefined ? "" : String(s), d === undefined ? "" : String(d)]);
  });
  def("sleep", function (ms) { sleepNative(+ms || 0); });
  def("Sleep", g.sleep);
  def("Quit", function () { quitNative(); throw new QuitSignal(); });
  def("ActiveXObject", function (name) { return com("create", 0, String(name), []); });
  def("CreateObject", g.ActiveXObject);

  // ---- constants ----------------------------------------------------------------
  var K = {
    // coordinates (GetActivePointX & co.)
    eePosView: 0, eePosLogicalA: 1, eePosLogical: 2, eePosLogicalW: 2,
    eePosCellLogical: 3, eePosCellView: 4,
    // Find / Replace flags (values of the EmEditor plug-in SDK FLAG_FIND_*)
    eeFindPrevious: 0, eeFindNext: 0x1, eeFindReplaceCase: 0x2,
    eeFindReplaceEscSeq: 0x4, eeFindReplaceSelOnly: 0x8, eeReplaceSelOnly: 0x8,
    eeReplaceAll: 0x10, eeFindReplaceQuiet: 0x20, eeFindReplaceOnlyWord: 0x40,
    eeFindAround: 0x80, eeFindReplaceRegExp: 0x100, eeFindReplaceOpenDoc: 0x8000,
    eeFindMatchDotNL: 0x10000, eeFindSaveHistory: 0x40000, eeFindCount: 0x80000,
    eeFindBookmark: 0x100000, eeFindSelectAll: 0x200000, eeFindOutput: 0x1000000,
    eeFindExtract: 0x8000000, eeFindReplaceEmbeddedNL: 0x20000000,
    eeFindFileNamesOnly: 0x800, eeFindLineOnly: 0, eeFindMatchedOnly: 0x800000,
    eeFindFileAndLine: 0x80000000,
    // nExFlags (the high 32 bits of the SDK flags)
    eeExFindRegular: 0, eeExFindSeparateCRLF: 0x1, eeExFindRegexBoost: 0x2,
    eeExFindRegexOnigmo: 0x4, eeExFindRegexOnigmoPerl: 0x6, eeExFindInsertColumn: 0x10,
    eeExFindMatchNL: 0x20, eeExFindNumberRange: 0x1000, eeExFindFuzzy: 0x10000,
    eeExFindCountFrequency: 0x80000, eeExFindBOL: 0x100000, eeExFindEOL: 0x200000,
    eeExFindLookaround: 0x400000, eeExFindNoOverlap: 0x800000,
    // Find in files
    eeFindReplaceRecursive: 0x400, eeFindReplaceBackup: 0x2000, eeFindReplaceKeepOpen: 0x1000,
    eeFindIgnoreFiles: 0x4000, eeFindTruncate: 0x8000,
    // StartOfLine / EndOfLine
    eeLineView: 0, eeLineLogical: 1, eeLineHomeText: 4,
    // GetLine
    eeGetLineWithNewLines: 1, eeGetLineView: 2,
    // selection.Mode
    eeModeStream: 0, eeModeLine: 1, eeModeBox: 2, eeModeKeyboard: 0x100, eeModeMask: 0xff,
    // Copy flags
    eeCopyUnicode: 1, eeCopyAnsi: 2,
    // QueryStatusByID
    eeStatusEnabled: 0x1, eeStatusLatched: 0x2,
    // Encodings (code pages)
    eeEncodingSystemDefault: 0, eeEncodingUTF8: 65001, eeEncodingUTF7: 65000,
    eeEncodingUTF16LE: 65537, eeEncodingUnicode: 65537, eeEncodingUTF16BE: 65538,
    eeEncodingUnicodeBigEndian: 65538, eeEncodingWesternEuropean: 1252,
    eeEncodingCentralEuropean: 1250, eeEncodingCyrillic: 1251, eeEncodingJapanese: 932,
    eeEncodingSimplifiedChinese: 936, eeEncodingTraditionalChinese: 950, eeEncodingKorean: 949,
    eeEncodingGreek: 1253, eeEncodingTurkish: 1254, eeEncodingHebrew: 1255,
    eeEncodingArabic: 1256, eeEncodingBaltic: 1257, eeEncodingVietnamese: 1258,
    eeEncodingThai: 874,
    // OpenFile / SaveAs flags
    eeOpenAllowNewWindow: 1, eeOpenDetectAll: 0x100, eeSaveAsUnicode: 0, eeSaveREOnly: 0,
    eeOpenDetectCharset: 0x80, eeOpenDetectUnicode: 0x20, eeOpenDetectUTF8: 0x40,
    // plug-ins
    eePluginQueryStatus: 2, eePluginUserMessage: 3, eePluginExecuteCommand: 1
  };
  Object.keys(K).forEach(function (k) { def(k, K[k]); });
})(globalThis);
