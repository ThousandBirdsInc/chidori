// Minimal DOM for running react-dom outside a browser. Pure JavaScript and
// engine-neutral: Bun and chidori-js execute exactly this file, so the
// benchmark compares engines, not host DOM implementations.
(function (g) {
  function Node(type, name, doc) {
    this.nodeType = type; this.nodeName = name; this.ownerDocument = doc;
    this.parentNode = null; this.firstChild = null; this.lastChild = null;
    this.previousSibling = null; this.nextSibling = null;
  }
  var NP = Node.prototype;
  NP.appendChild = function (c) { return this.insertBefore(c, null); };
  NP.insertBefore = function (c, ref) {
    if (c.parentNode) c.parentNode.removeChild(c);
    c.parentNode = this;
    if (ref) {
      var p = ref.previousSibling;
      c.previousSibling = p; c.nextSibling = ref; ref.previousSibling = c;
      if (p) p.nextSibling = c; else this.firstChild = c;
    } else {
      var l = this.lastChild;
      c.previousSibling = l; c.nextSibling = null;
      if (l) l.nextSibling = c; else this.firstChild = c;
      this.lastChild = c;
    }
    return c;
  };
  NP.removeChild = function (c) {
    var p = c.previousSibling, n = c.nextSibling;
    if (p) p.nextSibling = n; else this.firstChild = n;
    if (n) n.previousSibling = p; else this.lastChild = p;
    c.parentNode = c.previousSibling = c.nextSibling = null;
    return c;
  };
  NP.contains = function (o) { for (; o; o = o.parentNode) if (o === this) return true; return false; };
  NP.addEventListener = function () {};
  NP.removeEventListener = function () {};
  NP.getRootNode = function () { var n = this; while (n.parentNode) n = n.parentNode; return n; };
  Object.defineProperty(NP, 'childNodes', { get: function () {
    var out = []; for (var c = this.firstChild; c; c = c.nextSibling) out.push(c); return out; } });
  Object.defineProperty(NP, 'textContent', {
    get: function () {
      if (this.nodeType === 3 || this.nodeType === 8) return this.data;
      var s = ''; for (var c = this.firstChild; c; c = c.nextSibling) s += c.textContent; return s;
    },
    set: function (v) {
      if (this.nodeType === 3 || this.nodeType === 8) { this.data = String(v); return; }
      while (this.firstChild) this.removeChild(this.firstChild);
      if (v !== '' && v != null) this.appendChild(this.ownerDocument.createTextNode(String(v)));
    } });
  Object.defineProperty(NP, 'nodeValue', {
    get: function () { return this.nodeType === 3 || this.nodeType === 8 ? this.data : null; },
    set: function (v) { if (this.nodeType === 3 || this.nodeType === 8) this.data = String(v); } });

  var HTML_NS = 'http://www.w3.org/1999/xhtml';
  function Element(name, doc, ns) {
    Node.call(this, 1, name.toUpperCase(), doc);
    this.tagName = this.nodeName; this.localName = name; this.namespaceURI = ns || HTML_NS;
    this.attributes = {}; this.style = {}; this.value = ''; this.checked = false;
  }
  var EP = Element.prototype = Object.create(NP);
  EP.constructor = Element;
  EP.setAttribute = function (k, v) { this.attributes[k] = String(v); };
  EP.getAttribute = function (k) { var v = this.attributes[k]; return v === undefined ? null : v; };
  EP.hasAttribute = function (k) { return k in this.attributes; };
  EP.removeAttribute = function (k) { delete this.attributes[k]; };
  EP.setAttributeNS = function (_ns, k, v) { this.attributes[k] = String(v); };
  EP.removeAttributeNS = function (_ns, k) { delete this.attributes[k]; };
  EP.focus = function () {}; EP.blur = function () {};
  Object.defineProperty(EP, 'className', {
    get: function () { return this.attributes['class'] || ''; },
    set: function (v) { this.attributes['class'] = String(v); } });
  Object.defineProperty(EP, 'id', {
    get: function () { return this.attributes.id || ''; },
    set: function (v) { this.attributes.id = String(v); } });
  var ESC = { '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;' };
  function esc(s) { return String(s).replace(/[&<>"]/g, function (c) { return ESC[c]; }); }
  function serialize(n, out) {
    if (n.nodeType === 3) { out.push(esc(n.data)); return; }
    if (n.nodeType === 8) { out.push('<!--', n.data, '-->'); return; }
    out.push('<', n.localName);
    var keys = Object.keys(n.attributes).sort();
    for (var i = 0; i < keys.length; i++) out.push(' ', keys[i], '="', esc(n.attributes[keys[i]]), '"');
    var sk = Object.keys(n.style).sort(), st = '';
    for (var j = 0; j < sk.length; j++) if (n.style[sk[j]] !== '') st += sk[j] + ':' + n.style[sk[j]] + ';';
    if (st) out.push(' style="', esc(st), '"');
    out.push('>');
    for (var c = n.firstChild; c; c = c.nextSibling) serialize(c, out);
    out.push('</', n.localName, '>');
  }
  Object.defineProperty(EP, 'innerHTML', {
    get: function () { var out = []; for (var c = this.firstChild; c; c = c.nextSibling) serialize(c, out); return out.join(''); },
    set: function (v) { this.textContent = v; } });
  Object.defineProperty(EP, 'outerHTML', { get: function () { var out = []; serialize(this, out); return out.join(''); } });

  function Document() {
    Node.call(this, 9, '#document', null);
    this.documentElement = new Element('html', this);
    this.body = new Element('body', this);
    this.appendChild(this.documentElement); this.documentElement.appendChild(this.body);
    this.defaultView = g; this.activeElement = this.body;
  }
  var DP = Document.prototype = Object.create(NP);
  DP.createElement = function (n) { return new Element(n, this); };
  DP.createElementNS = function (ns, n) { return new Element(n, this, ns); };
  DP.createTextNode = function (t) { var n = new Node(3, '#text', this); n.data = String(t); return n; };
  DP.createComment = function (t) { var n = new Node(8, '#comment', this); n.data = String(t); return n; };
  DP.createDocumentFragment = function () { return new Node(11, '#document-fragment', this); };

  g.window = g; g.self = g;
  g.Node = Node; g.Element = Element; g.HTMLElement = Element; g.HTMLIFrameElement = function () {};
  g.document = new Document();
  g.navigator = { userAgent: 'bench' };
  g.location = { protocol: 'http:', href: 'http://bench/' };
  // Deterministic task queue: timers and message ports run when the driver
  // drains them, so every engine sees the same schedule.
  var tasks = [];
  g.__tasks = tasks;
  g.__drain = function () { for (var i = 0; i < tasks.length; i++) tasks[i](); tasks.length = 0; };
  g.setTimeout = function (f) { tasks.push(f); return tasks.length; };
  g.clearTimeout = function () {};
  g.MessageChannel = undefined;
  g.requestAnimationFrame = function (f) { tasks.push(f); return tasks.length; };
  g.cancelAnimationFrame = function () {};
  var t = 0;
  g.performance = { now: function () { return (t += 0.01); } };
})(globalThis);
