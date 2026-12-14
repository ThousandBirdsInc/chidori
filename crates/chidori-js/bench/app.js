// A console-style admin UI: a toolbar, a filterable table of resources with
// status badges and nested action menus, a detail pane with a form, and a log
// tail. Mounted once, then driven through a fixed script of edits.
(function (g) {
  var h = React.createElement, useState = React.useState, useMemo = React.useMemo,
      useReducer = React.useReducer, useCallback = React.useCallback, memo = React.memo;
  var seed = 7;
  function rnd(n) { seed = (seed * 1103515245 + 12345) >>> 0; return seed % n; }
  var REGIONS = ['us-east-1', 'us-west-2', 'eu-west-1', 'ap-south-1', 'sa-east-1'];
  var KINDS = ['worker', 'queue', 'bucket', 'database', 'function', 'cache', 'gateway'];
  var STATES = ['running', 'pending', 'stopped', 'degraded'];
  function makeRows(n) {
    var rows = [];
    for (var i = 0; i < n; i++) rows.push({
      id: 'res-' + (1000 + i), name: KINDS[rnd(KINDS.length)] + '-' + rnd(9000),
      kind: KINDS[rnd(KINDS.length)], region: REGIONS[rnd(REGIONS.length)],
      state: STATES[rnd(STATES.length)], cpu: rnd(100), mem: rnd(64000),
      tags: { team: 'team-' + rnd(12), tier: rnd(3) === 0 ? 'gold' : 'std' } });
    return rows;
  }
  function reducer(s, a) {
    switch (a.type) {
      case 'filter': return Object.assign({}, s, { filter: a.value });
      case 'select': return Object.assign({}, s, { selected: a.id });
      case 'sort': return Object.assign({}, s, { sort: a.key, asc: s.sort === a.key ? !s.asc : true });
      case 'rename': return Object.assign({}, s, { rows: s.rows.map(function (r) {
        return r.id === a.id ? Object.assign({}, r, { name: a.name }) : r; }) });
      case 'tick': return Object.assign({}, s, {
        rows: s.rows.map(function (r, i) { return i % a.every === a.phase
          ? Object.assign({}, r, { cpu: (r.cpu + 13) % 100, state: STATES[(i + a.phase) % 4] }) : r; }),
        log: s.log.concat([{ n: s.log.length, msg: 'tick ' + a.phase + ' updated every ' + a.every }]).slice(-40) });
      case 'remove': return Object.assign({}, s, { rows: s.rows.filter(function (r) { return r.id !== a.id; }) });
      case 'add': return Object.assign({}, s, { rows: makeRows(a.n).concat(s.rows) });
    }
    return s;
  }
  function Badge(p) { return h('span', { className: 'badge badge-' + p.state, title: p.state }, p.state); }
  function Meter(p) {
    return h('div', { className: 'meter' },
      h('div', { className: 'meter-fill', style: { width: p.value + '%' } }),
      h('span', { className: 'meter-label' }, p.value + '%'));
  }
  function Menu(p) {
    return h('ul', { className: 'menu' }, ['restart', 'stop', 'logs', 'delete'].map(function (a) {
      return h('li', { key: a }, h('button', { type: 'button', 'data-action': a, onClick: function () { p.onAction(a, p.id); } }, a)); }));
  }
  var Row = memo(function Row(p) {
    var r = p.row;
    return h('tr', { className: p.selected ? 'row selected' : 'row', 'data-id': r.id },
      h('td', null, h('a', { href: '#/' + r.id, onClick: function () { p.onSelect(r.id); } }, r.name)),
      h('td', null, r.kind), h('td', null, r.region),
      h('td', null, h(Badge, { state: r.state })),
      h('td', null, h(Meter, { value: r.cpu })),
      h('td', { className: 'num' }, (r.mem / 1024).toFixed(1) + ' GiB'),
      h('td', null, Object.keys(r.tags).map(function (k) { return h('span', { key: k, className: 'tag' }, k + '=' + r.tags[k]); })),
      h('td', null, h(Menu, { id: r.id, onAction: p.onAction })));
  });
  function Table(p) {
    var rows = useMemo(function () {
      var f = p.filter.toLowerCase();
      var out = p.rows.filter(function (r) { return !f || r.name.indexOf(f) >= 0 || r.region.indexOf(f) >= 0; });
      var k = p.sort, dir = p.asc ? 1 : -1;
      out.sort(function (a, b) { return a[k] < b[k] ? -dir : a[k] > b[k] ? dir : 0; });
      return out;
    }, [p.rows, p.filter, p.sort, p.asc]);
    return h('table', { className: 'grid' },
      h('thead', null, h('tr', null, ['name', 'kind', 'region', 'state', 'cpu', 'mem', 'tags', ''].map(function (c) {
        return h('th', { key: c, onClick: function () { p.onSort(c); }, 'aria-sort': p.sort === c ? (p.asc ? 'ascending' : 'descending') : 'none' }, c); }))),
      h('tbody', null, rows.map(function (r) {
        return h(Row, { key: r.id, row: r, selected: r.id === p.selected, onSelect: p.onSelect, onAction: p.onAction }); })),
      h('tfoot', null, h('tr', null, h('td', { colSpan: 8 }, rows.length + ' of ' + p.rows.length + ' resources'))));
  }
  function Field(p) {
    return h('label', { className: 'field' }, h('span', null, p.label),
      h('input', { name: p.name, value: p.value, readOnly: !p.onChange, onChange: p.onChange || undefined }));
  }
  function Detail(p) {
    var r = p.row;
    if (!r) return h('aside', { className: 'detail empty' }, 'Select a resource');
    return h('aside', { className: 'detail' }, h('h2', null, r.name),
      h('form', null, h(Field, { label: 'Name', name: 'name', value: r.name, onChange: function () {} }),
        h(Field, { label: 'Region', name: 'region', value: r.region }),
        h(Field, { label: 'Kind', name: 'kind', value: r.kind }),
        h('fieldset', null, h('legend', null, 'Tags'), Object.keys(r.tags).map(function (k) {
          return h(Field, { key: k, label: k, name: 'tag-' + k, value: r.tags[k] }); }))),
      h('dl', null, h('dt', null, 'cpu'), h('dd', null, h(Meter, { value: r.cpu })),
        h('dt', null, 'state'), h('dd', null, h(Badge, { state: r.state }))));
  }
  function Log(p) {
    return h('ol', { className: 'log' }, p.entries.map(function (e) {
      return h('li', { key: e.n }, h('time', null, '#' + e.n), ' ', e.msg); }));
  }
  function App(p) {
    var st = useReducer(reducer, null, function () {
      return { rows: makeRows(p.n), filter: '', selected: null, sort: 'name', asc: true, log: [] }; });
    var s = st[0], dispatch = st[1];
    g.__dispatch = dispatch;
    var onSelect = useCallback(function (id) { dispatch({ type: 'select', id: id }); }, []);
    var onSort = useCallback(function (key) { dispatch({ type: 'sort', key: key }); }, []);
    var onAction = useCallback(function (a, id) { if (a === 'delete') dispatch({ type: 'remove', id: id }); }, []);
    var counts = useMemo(function () {
      var c = {}; s.rows.forEach(function (r) { c[r.state] = (c[r.state] || 0) + 1; }); return c; }, [s.rows]);
    var sel = null;
    for (var i = 0; i < s.rows.length; i++) if (s.rows[i].id === s.selected) { sel = s.rows[i]; break; }
    return h('div', { className: 'console' },
      h('header', { className: 'toolbar' }, h('h1', null, 'Resources'),
        h('input', { type: 'search', value: s.filter, onChange: function () {}, placeholder: 'Filter' }),
        STATES.map(function (k) { return h('span', { key: k, className: 'count' }, k + ': ' + (counts[k] || 0)); })),
      h('main', null, h(Table, { rows: s.rows, filter: s.filter, sort: s.sort, asc: s.asc, selected: s.selected,
        onSelect: onSelect, onSort: onSort, onAction: onAction }), h(Detail, { row: sel })),
      h('footer', null, h(Log, { entries: s.log })));
  }
  function hash(s) { var x = 2166136261; for (var i = 0; i < s.length; i++) { x ^= s.charCodeAt(i); x = Math.imul(x, 16777619); } return (x >>> 0).toString(16); }
  g.__bench = {
    mount: function (n) {
      var root = document.createElement('div'); document.body.appendChild(root);
      g.__root = root;
      ReactDOM.render(h(App, { n: n }), root);
      __drain();
      return hash(root.innerHTML);
    },
    edit: function (rounds) {
      var d = function (a) { ReactDOM.flushSync(function () { g.__dispatch(a); }); __drain(); };
      var sorts = ['cpu', 'region', 'mem', 'name', 'state'], filters = ['us-', 'worker', '', 'eu', 'e-1', ''];
      for (var i = 0; i < rounds; i++) {
        d({ type: 'tick', every: 3 + (i % 5), phase: i % 3 });
        d({ type: 'select', id: 'res-' + (1000 + (i * 37) % 300) });
        d({ type: 'rename', id: 'res-' + (1000 + (i * 53) % 300), name: 'renamed-' + i });
        if (i % 4 === 0) d({ type: 'sort', key: sorts[(i / 4) % sorts.length] });
        if (i % 6 === 0) d({ type: 'filter', value: filters[(i / 6) % filters.length] });
        if (i % 10 === 9) { d({ type: 'remove', id: 'res-' + (1000 + i) }); d({ type: 'add', n: 2 }); }
      }
      d({ type: 'filter', value: '' });
      return hash(g.__root.innerHTML);
    }
  };
})(globalThis);
