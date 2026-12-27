const T = window.__TAURI__;
const invoke = (c, a) => T.core.invoke(c, a);
const dialogApi = T.dialog;

const S = { snap: null, view: { t: 'home' }, timeline: [], notes: [], noteId: null, modalQueue: [], modal: null, autostart: false, batteryOk: true, saving: null, speed: {}, reqNames: {} };

/* Телефон отличается не только шириной: нет трея, перетаскивания и обычных путей к файлам */
const phone = /Android/i.test(navigator.userAgent);
/* Узкий экран показывает либо список, либо открытый раздел */
const narrow = matchMedia('(max-width: 720px)');

/* Мелкие помощники */
function h(tag, attrs = {}, ...kids) {
  const e = document.createElement(tag);
  for (const [k, v] of Object.entries(attrs || {})) {
    if (v === undefined || v === null || v === false) continue;
    if (k.startsWith('on')) e.addEventListener(k.slice(2).toLowerCase(), v);
    else if (k === 'class') e.className = v;
    else if (k === 'value') e.value = v;
    else if (k === 'checked') e.checked = !!v;
    else e.setAttribute(k, v === true ? '' : v);
  }
  for (const c of kids.flat()) if (c !== null && c !== undefined && c !== false) e.append(c);
  return e;
}
const $ = (s) => document.querySelector(s);
const svgEl = (t, a = {}) => { const e = document.createElementNS('http://www.w3.org/2000/svg', t); for (const k in a) e.setAttribute(k, a[k]); return e; };

function size(n) {
  if (n < 1024) return `${n} Б`;
  const u = ['КБ', 'МБ', 'ГБ', 'ТБ']; let i = -1;
  do { n /= 1024; i++; } while (n >= 1024 && i < 3);
  return `${n.toFixed(n < 10 ? 1 : 0)} ${u[i]}`;
}
const speedText = (b) => `${size(b)}/с`;
function plural(n, a, b, c) { const x = n % 100, y = n % 10; if (x > 10 && x < 20) return c; if (y === 1) return a; if (y >= 2 && y <= 4) return b; return c; }
function clock(ts) {
  const d = new Date(ts), now = new Date();
  const t = d.toLocaleTimeString('ru-RU', { hour: '2-digit', minute: '2-digit' });
  return d.toDateString() === now.toDateString() ? t : `${d.toLocaleDateString('ru-RU', { day: 'numeric', month: 'short' })}, ${t}`;
}
function toast(msg, bad) {
  const t = h('div', { class: 'toast' + (bad ? ' bad' : '') }, msg);
  $('#toasts').append(t);
  setTimeout(() => t.remove(), bad ? 7000 : 3500);
}
async function call(c, a) {
  try { return await invoke(c, a); } catch (e) { toast(String(e), true); throw e; }
}
/* На ПК системное окно, на телефоне проводник Android. Пустой список: передумали */
async function pickPaths(directory) {
  if (phone) return call('pick_files', { directory });
  const r = await dialogApi.open({ multiple: !directory, directory });
  return r ? [].concat(r) : [];
}
const isUrl = (t) => /^https?:\/\/\S+$/i.test(t.trim());
const setSettings = (patch) => { S.snap.settings = { ...S.snap.settings, ...patch }; return call('update_settings', { settings: S.snap.settings }); };
/* Режим сохранения пачки: общая папка или своя папка с датой и временем */
function batchToggle(label, title) {
  return h('label', { class: 'check', title },
    h('input', { type: 'checkbox', checked: S.snap.settings.batchFolders, onChange: (e) => setSettings({ batchFolders: e.target.checked }) }), label);
}
const peer = (id) => S.snap?.peers.find((p) => p.id === id);
const hostOf = (a) => (a || '').replace(/:\d+$/, '');

/* Значки устройств: контур, как условное обозначение на чертеже */
function devIcon(os) {
  const s = svgEl('svg', { viewBox: '0 0 20 20', 'aria-hidden': 'true' });
  const shapes = os === 'android'
    ? [['rect', { x: 6, y: 2, width: 8, height: 16, rx: 1 }], ['line', { x1: 9, y1: 15.5, x2: 11, y2: 15.5 }]]
    : [['rect', { x: 3, y: 4, width: 14, height: 9.5, rx: 1 }], ['line', { x1: 1, y1: 16, x2: 19, y2: 16 }]];
  for (const [t, a] of shapes) s.append(svgEl(t, a));
  return s;
}

/* Мост: фермы между двумя опорами. Постоянный, понтонный или ещё не построенный */
const BAYS = 12;
function truss(mode) {
  const W = 480, x0 = 12, w = (W - x0 * 2) / BAYS, top = 10, bot = 44;
  const s = svgEl('svg', { viewBox: `0 0 ${W} 64`, class: 'truss' + (mode === 'guest' ? ' pontoon' : ''), 'aria-hidden': 'true' });
  const line = (p, a, b, c, d) => p.append(svgEl('line', { x1: a, y1: b, x2: c, y2: d }));
  for (let i = 0; i < BAYS; i++) {
    const x = x0 + i * w;
    const g = svgEl('g', { class: 'bay' });
    if (mode === 'none' && i >= BAYS * 0.3 && i < BAYS * 0.7) g.classList.add('gone');
    line(g, x, top, x + w, top); line(g, x, bot, x + w, bot); line(g, x + w, top, x + w, bot);
    if (i % 2 === 0) line(g, x, bot, x + w, top); else line(g, x, top, x + w, bot);
    s.append(g);
  }
  const pier = svgEl('g', { class: 'pier' });
  line(pier, x0, 2, x0, 62); line(pier, W - x0, 2, W - x0, 62);
  line(pier, x0 - 9, 62, x0 + 9, 62); line(pier, W - x0 - 9, 62, W - x0 + 9, 62);
  s.append(pier);
  return s;
}
function paintTruss(p) {
  const bays = document.querySelectorAll('.truss .bay');
  const lit = p === null ? -1 : Math.round(p * BAYS);
  bays.forEach((b, i) => { b.classList.toggle('lit', p !== null && i < lit); b.classList.toggle('done', p === null); });
}

/* Боковая панель */
function renderRail() {
  const s = S.snap; if (!s) return;
  const ip = s.addrs.find((a) => !a.virt)?.ip || s.addrs[0]?.ip;
  $('#brand').replaceChildren(h('span', { class: 'word' }, 'Көпір'), h('span', { class: 'me', title: s.settings.name }, ip ? `${s.settings.name}, ${ip}` : `${s.settings.name}, нет сети`));

  const busy = new Set(s.transfers.filter((t) => t.state === 'active').map((t) => t.peer));
  const row = (p) => {
    const sub = p.kind === 'nearby' ? 'В этой сети'
      : p.connected ? (busy.has(p.id) ? 'Идёт передача' : p.rttMs != null ? `На связи, ${p.rttMs < 1 ? 'меньше 1' : Math.round(p.rttMs)} мс` : 'На связи')
        : p.reachable ? 'Подключается' : 'Не в сети';
    return h('button', { class: `dev${p.connected ? ' on' : ''}${busy.has(p.id) ? ' busy' : ''}`, 'aria-current': S.view.t === 'peer' && S.view.id === p.id ? 'true' : 'false', onClick: () => go({ t: 'peer', id: p.id }) },
      devIcon(p.os), h('span', { class: 'n' }, p.name), h('span', { class: 'lamp' }), h('span', { class: 's' }, sub));
  };
  const box = $('#devices'); box.replaceChildren();
  const groups = [['Свои устройства', 'trusted'], ['На один раз', 'guest'], ['Рядом', 'nearby']];
  for (const [title, kind] of groups) {
    const list = s.peers.filter((p) => p.kind === kind);
    if (list.length) box.append(h('div', { class: 'group' }, title), ...list.map(row));
  }
  if (!s.peers.length) box.append(h('p', { class: 'rail-empty' }, phone ? 'Устройств пока нет. Запустите Көпір на компьютере и подключите телефон к той же сети Wi-Fi.' : 'Устройств пока нет. Запустите Көпір на другом компьютере в этой сети.'));
  box.append(h('button', { class: 'linkish', onClick: connectByAddress }, 'Подключить по адресу'));

  const tool = (t, label, badge) => h('button', { class: 'tool', 'aria-current': S.view.t === t ? 'true' : 'false', onClick: () => go({ t }) }, label, badge ? h('span', { class: 'badge' }, badge) : null);
  $('#tools').replaceChildren(tool('notes', 'Заметки'), tool('guest', 'Гость по QR-коду', s.guest ? 'открыт' : null), tool('settings', 'Настройки'));
}

/* Навигация. На телефоне разделы ложатся в историю, чтобы работала системная кнопка «Назад» */
function go(v) {
  if (phone) {
    if (v.t === 'home') history.replaceState(null, '');
    else if (v.t !== S.view.t || v.id !== S.view.id) history.pushState({ v }, '');
  }
  show(v);
}
function setView(v) {
  // Недописанную заметку сохраняем, пока её поля ещё на экране.
  S.saving = flushNote();
  S.view = v;
  document.body.dataset.view = v.t;
}
function show(v) {
  setView(v);
  renderRail();
  renderMain();
}
function back() {
  if (history.state?.v) history.back(); else go({ t: 'home' });
}
function renderTopbar() {
  const v = S.view;
  const title = v.t === 'peer' ? peer(v.id)?.name : { notes: 'Заметки', guest: 'Гость по QR-коду', settings: 'Настройки' }[v.t];
  $('#topbar').replaceChildren(h('button', { class: 'back', 'aria-label': 'Назад', onClick: back }, '←'), h('b', {}, title || ''));
}
async function renderMain() {
  const v = S.view;
  renderTopbar();
  if (v.t === 'peer') {
    const p = peer(v.id);
    if (!p) { setView({ t: 'home' }); renderRail(); return renderHome(); }
    if (p.kind === 'nearby') return renderNearby(p);
    return renderPeer(p);
  }
  if (v.t === 'notes') return renderNotes();
  if (v.t === 'guest') return renderGuest();
  if (v.t === 'settings') return renderSettings();
  renderHome();
}

function renderHome() {
  const s = S.snap; S.mounted = 'home';
  const addrs = s.addrs.filter((a) => !a.virt);
  $('#main').replaceChildren(h('div', { class: 'pad' },
    h('h1', { class: 'title' }, 'Выберите устройство'),
    h('p', { class: 'lead' }, s.peers.length ? 'Слева устройства этой сети. Свои подключаются сами, с остальными нужно связаться один раз.' : 'Устройства с запущенным Көпір появятся слева сами. Если их нет, подключитесь по адресу или откройте гостевую страницу для телефона.'),
    h('div', { style: 'margin:28px 0 8px;max-width:640px' }, truss('none')),
    addrs.length ? h('p', { class: 'lead' }, `Адрес этого устройства: ${addrs.map((a) => a.ip).join(', ')}`) : h('p', { class: 'lead err' }, 'Нет подключения к локальной сети.')));
}

function renderNearby(p) {
  S.mounted = 'nearby';
  $('#main').replaceChildren(h('div', { class: 'pad' },
    h('h1', { class: 'title' }, p.name),
    h('p', { class: 'lead' }, `В этой сети, адрес ${hostOf(p.addr)}. Отпечаток ${p.shortId}.`),
    h('div', { class: 'ways' },
      h('div', { class: 'way' }, h('h3', {}, 'Постоянно'), h('p', {}, 'Для своих устройств. На том устройстве появится код, его нужно ввести здесь. Дальше они соединяются сами.'),
        h('button', { class: 'btn primary', onClick: () => startPair(p.id, p.name) }, 'Подключить постоянно')),
      h('div', { class: 'way' }, h('h3', {}, 'Один раз'), h('p', {}, 'Для гостей. На том устройстве подтвердят запрос. После отключения ничего не сохранится.'),
        h('button', { class: 'btn', onClick: () => startGuest(p.id, p.name) }, 'Подключить один раз')))));
}

/* Экран устройства: мост сверху, лента, поле ввода */
async function renderPeer(p) {
  const key = `peer:${p.id}`;
  if (S.mounted !== key) {
    S.mounted = key;
    S.timeline = await invoke('get_timeline', { peer: p.id });
    const header = h('div', { class: 'span', id: 'span' });
    const feed = h('div', { class: 'feed', id: 'feed' });
    $('#main').replaceChildren(header, feed, composer(p));
    renderFeed();
  }
  renderSpan(peer(p.id) || p);
  const c = $('#composer'); if (c) c.dataset.off = p.connected ? '' : '1';
  document.querySelectorAll('[data-needs-conn]').forEach((b) => { b.disabled = !p.connected; });
}

function renderSpan(p) {
  const s = S.snap;
  const mode = !p.connected ? 'none' : p.kind === 'guest' ? 'guest' : 'steel';
  const box = $('#span'); if (!box) return;
  const active = s.transfers.find((t) => t.peer === p.id && t.state === 'active');
  const ip = s.addrs.find((a) => !a.virt)?.ip || '';
  const lines = [];
  if (p.kind === 'guest') lines.push('Подключение на один раз.');
  else if (p.connected) lines.push('Постоянное подключение.');
  else lines.push(p.reachable ? 'Подключается.' : 'Не в сети. Подключится само, когда появится.');
  if (S.speed[p.id]) lines.push(S.speed[p.id]);
  box.replaceChildren(
    h('div', { class: 'span-row' },
      h('div', { class: 'end' }, h('b', {}, s.settings.name), h('small', {}, ip)),
      truss(mode),
      h('div', { class: 'end far' }, h('b', { title: p.name }, p.name), h('small', {}, hostOf(p.addr) || p.shortId))),
    h('div', { class: 'span-meta' },
      h('span', { class: 'status' }, lines.join(' ')),
      p.kind === 'trusted' ? h('label', { class: 'check' }, h('input', { type: 'checkbox', checked: p.clipboardSync, onChange: (e) => call('set_clipboard_sync', { peer: p.id, on: e.target.checked }) }), 'Общий буфер обмена') : null,
      p.connected ? h('button', { class: 'btn', onClick: () => runSpeed(p.id) }, 'Замерить скорость') : null,
      p.kind === 'guest' ? h('button', { class: 'btn', onClick: () => call('disconnect', { peer: p.id }) }, 'Отключить') : null,
      p.kind === 'trusted' ? h('button', { class: 'btn', onClick: () => askForget(p) }, 'Забыть') : null,
      phone && p.clipboardSync ? h('span', { class: 'note' }, 'С телефона буфер уходит, только пока Көпір на экране: так устроен Android.') : null));
  paintTruss(active ? (active.total ? active.done / active.total : 0) : null);
}

async function runSpeed(id) {
  S.speed[id] = 'Замеряю скорость, 6 секунд.';
  renderSpan(peer(id));
  try {
    const r = await invoke('speedtest', { peer: id });
    S.speed[id] = `Отдача ${Math.round(r.upMbps)} Мбит/с, приём ${Math.round(r.downMbps)} Мбит/с.`;
  } catch (e) { S.speed[id] = null; toast(String(e), true); }
  if (S.view.id === id) renderSpan(peer(id));
}

function composer(p) {
  const ta = h('textarea', { id: 'msg', rows: 1, placeholder: p.kind === 'trusted' && !narrow.matches ? 'Текст или ссылка. Ссылку можно сразу открыть на том устройстве' : 'Текст или ссылка', 'aria-label': 'Сообщение' });
  const openBtn = h('button', { class: 'btn', hidden: true, 'data-needs-conn': '1', title: 'Сразу откроет ссылку в браузере на том устройстве', onClick: () => send(true) }, 'Открыть там');
  const send = async (open) => {
    const text = ta.value;
    if (!text.trim()) return;
    await call('send_text', { peer: p.id, text, open: !!open });
    ta.value = ''; fit();
  };
  const fit = () => { ta.style.height = 'auto'; ta.style.height = `${Math.min(ta.scrollHeight + 2, 140)}px`; openBtn.hidden = !(p.kind === 'trusted' && isUrl(ta.value)); };
  ta.addEventListener('input', fit);
  ta.addEventListener('keydown', (e) => { if (e.key === 'Enter' && !e.shiftKey && !phone) { e.preventDefault(); send(false); } });
  const pick = async (directory) => {
    const paths = await pickPaths(directory);
    if (paths.length) sendPaths(p.id, paths);
  };
  return h('div', { class: 'composer', id: 'composer' },
    h('div', { class: 'left' },
      h('button', { class: 'btn', 'data-needs-conn': '1', onClick: () => pick(false) }, 'Файлы'),
      h('button', { class: 'btn', 'data-needs-conn': '1', onClick: () => pick(true) }, 'Папку'),
      h('button', { class: 'btn', 'data-needs-conn': '1', title: 'Отправить текст из буфера обмена', onClick: () => call('send_clipboard', { peer: p.id }) }, 'Буфер')),
    ta,
    h('div', { class: 'right' }, openBtn, h('button', { class: 'btn primary', 'data-needs-conn': '1', onClick: () => send(false) }, 'Отправить')),
    h('div', { class: 'composer-opts' },
      batchToggle('Каждую отправку файлов — в отдельную папку с датой и временем', 'Выключено: всё ложится в общую папку загрузок на том устройстве'),
      p.kind === 'trusted' ? h('span', { class: 'hint' }, 'Вставьте ссылку, и появится кнопка «Открыть там».') : null));
}

function sendPaths(id, paths) {
  return call('send_files', { peer: id, paths, batch: !!S.snap.settings.batchFolders });
}

function renderFeed() {
  const f = $('#feed'); if (!f) return;
  f.replaceChildren();
  if (!S.timeline.length) f.append(h('p', { class: 'feed-empty' }, phone ? 'Выберите файлы или напишите текст внизу. Из других приложений отправляйте через «Поделиться».' : 'Перетащите файлы в это окно или напишите текст внизу.'));
  for (const it of S.timeline) f.append(itemEl(it));
  f.scrollTop = f.scrollHeight;
}

function itemEl(it) {
  const body = it.kind === 'text' ? textEl(it) : transferEl(it.transfer);
  return h('div', { class: `item ${it.dir}`, 'data-item': it.id }, body, h('span', { class: 'when' }, clock(it.ts)));
}

function textEl(it) {
  const url = isUrl(it.text);
  return [h('div', { class: 'bubble' }, it.text), h('div', { class: 'acts' },
    url ? h('button', { onClick: () => call('open_url', { url: it.text.trim() }) }, 'Открыть') : null,
    h('button', { onClick: () => call('copy_text', { text: it.text }).then(() => toast('Скопировано')) }, 'Копировать'))];
}

/* Телефон открывает сам файл, ПК выделяет его в проводнике */
const REVEAL = phone ? 'Открыть' : 'Показать в папке';
const STATE_TEXT = { waiting: 'Ждёт подтверждения', done: 'Готово', partial: 'Готово, но не всё', failed: 'Не получилось', rejected: 'Отклонено', canceled: 'Отменено', paused: 'Связь прервалась. Продолжится само, когда устройство снова будет на связи' };

function transferEl(t) {
  const active = t.state === 'active' || t.state === 'waiting' || t.state === 'paused';
  const pct = t.total ? t.done / t.total : 0;
  const bad = ['failed', 'rejected', 'partial'].includes(t.state);
  let sub;
  if (t.state === 'active') {
    const eta = t.speed > 0 ? Math.ceil((t.total - t.done) / t.speed) : null;
    sub = `${size(t.done)} из ${size(t.total)}, ${speedText(t.speed)}${eta !== null ? `, ещё ${eta < 60 ? `${eta} с` : `${Math.ceil(eta / 60)} мин`}` : ''}`;
  } else if (t.state === 'paused') {
    sub = `${size(t.done)} из ${size(t.total)}. ${STATE_TEXT.paused}`;
  } else {
    sub = `${t.files} ${plural(t.files, 'файл', 'файла', 'файлов')}, ${size(t.total)}. ${STATE_TEXT[t.state]}${t.error ? `: ${t.error}` : ''}`;
  }
  return h('div', { class: `bubble file${bad ? ' bad' : ''}`, 'data-transfer': t.id },
    h('div', { class: 'name' }, t.title),
    t.state === 'active' || t.state === 'paused' ? h('div', { class: 'bar' + (t.state === 'paused' ? ' paused' : '') }, h('i', { style: `width:${(pct * 100).toFixed(1)}%` })) : null,
    h('div', { class: 'sub' }, sub),
    h('div', { class: 'acts', style: 'margin-top:4px' },
      active ? h('button', { onClick: () => call('cancel_transfer', { id: t.id }) }, 'Отменить') : null,
      t.savedTo && !['canceled', 'failed', 'paused', 'active', 'waiting'].includes(t.state) ? h('button', { onClick: () => call('reveal', { path: t.savedTo }) }, REVEAL) : null));
}

function onTransfer(t) {
  for (const it of S.timeline) if (it.kind === 'files' && it.transfer.id === t.id) it.transfer = t;
  if (S.snap) {
    S.snap.transfers = S.snap.transfers.filter((x) => x.id !== t.id);
    if (t.state === 'active' || t.state === 'waiting') S.snap.transfers.push(t);
  }
  const old = document.querySelector(`[data-transfer="${t.id}"]`);
  if (old) old.replaceWith(transferEl(t));
  if (S.view.t === 'peer' && S.view.id === t.peer) {
    if (t.state === 'active') paintTruss(t.total ? t.done / t.total : 0);
    else paintTruss(null);
  }
  renderRail();
  if (t.state !== 'waiting' && t.state !== 'active') dropModal(t.id);
  if (t.state === 'failed') toast(`${t.title}: ${t.error || 'передача не удалась'}`, true);
}

/* Подключение */
function startPair(target, name) {
  call('pair', { target }).then((req) => {
    S.reqNames[req] = name;
    setModal({ kind: 'dialing', req, name });
  });
}
function startGuest(target, name) {
  call('guest_connect', { target }).then((req) => {
    S.reqNames[req] = name;
    setModal({ kind: 'dialing', req, name });
  });
}
function connectByAddress() {
  const inp = h('input', { class: 'input', placeholder: '192.168.1.5', 'aria-label': 'Адрес устройства' });
  const go2 = (fn) => { const v = inp.value.trim(); if (v) { closeModal(); fn(v, v); } };
  showDialog(h('h2', {}, 'Подключить по адресу'),
    h('p', {}, 'Адрес указан на экране настроек другого устройства.'),
    h('div', { style: 'margin-top:14px' }, inp),
    h('div', { class: 'foot' }, h('button', { class: 'btn', onClick: closeModal }, 'Закрыть'), h('button', { class: 'btn', onClick: () => go2(startGuest) }, 'Один раз'), h('button', { class: 'btn primary', onClick: () => go2(startPair) }, 'Постоянно')));
  inp.focus();
}
function askForget(p) {
  showDialog(h('h2', {}, `Забыть ${p.name}?`),
    h('p', {}, 'Сопряжение будет разорвано на обоих устройствах, переписка с ним удалится. Чтобы подключиться снова, понадобится новый код.'),
    h('div', { class: 'foot' }, h('button', { class: 'btn', onClick: closeModal }, 'Оставить'),
      h('button', { class: 'btn danger', onClick: () => { closeModal(); call('forget', { peer: p.id }); } }, 'Забыть')));
}

/* Окна: важные запросы приходят из сети и ждут очереди */
const dlg = () => $('#modal');
function showDialog(...kids) {
  S.modal = S.modal || { kind: 'plain' };
  dlg().replaceChildren(...kids.filter(Boolean));
  if (!dlg().open) dlg().showModal();
}
function closeModal() {
  S.modal = null;
  dlg().close();
  const next = S.modalQueue.shift();
  if (next) setModal(next);
}
function queueModal(m) {
  if (S.modal && S.modal.kind !== 'dialing' && S.modal.req !== m.req) S.modalQueue.push(m); else setModal(m);
}
function dropModal(req) {
  S.modalQueue = S.modalQueue.filter((m) => m.req !== req);
  if (S.modal?.req === req) closeModal();
}
function setModal(m) {
  S.modal = m;
  const close = (fn) => () => { fn?.(); closeModal(); };
  if (m.kind === 'dialing') {
    showDialog(h('h2', {}, `Связываюсь с ${m.name}`), h('p', {}, 'Это займёт пару секунд.'),
      h('div', { class: 'foot' }, h('button', { class: 'btn', onClick: close(() => call('submit_code', { req: m.req, code: null })) }, 'Отменить')));
  } else if (m.kind === 'showCode') {
    showDialog(h('h2', {}, `${m.name} хочет подключиться`), h('p', {}, `Введите этот код на том устройстве. Адрес запроса: ${m.addr}.`),
      h('div', { class: 'code' }, m.code),
      h('p', {}, 'Если вы не запрашивали подключение, отмените его.'),
      h('div', { class: 'foot' }, h('button', { class: 'btn', onClick: close(() => call('cancel_pair', { req: m.req })) }, 'Отменить')));
  } else if (m.kind === 'enterCode') {
    const inp = h('input', { class: 'codein', inputmode: 'numeric', maxlength: 6, autocomplete: 'off', 'aria-label': 'Код с другого устройства' });
    const submit = () => { if (inp.value.length === 6) { call('submit_code', { req: m.req, code: inp.value }); setModal({ kind: 'dialing', req: m.req, name: m.name }); } };
    inp.addEventListener('input', () => { inp.value = inp.value.replace(/\D/g, ''); if (inp.value.length === 6) submit(); });
    inp.addEventListener('keydown', (e) => { if (e.key === 'Enter') submit(); });
    showDialog(h('h2', {}, 'Введите код'),
      m.wrong ? h('p', { class: 'err' }, `Код не подошёл. ${m.left === 1 ? 'Осталась 1 попытка' : `Осталось попыток: ${m.left}`}.`) : h('p', {}, `Шесть цифр на экране ${m.name}.`),
      inp,
      h('div', { class: 'foot' }, h('button', { class: 'btn', onClick: close(() => call('submit_code', { req: m.req, code: null })) }, 'Отменить'), h('button', { class: 'btn primary', onClick: submit }, 'Подключить')));
    inp.focus();
  } else if (m.kind === 'guestAsk') {
    showDialog(h('h2', {}, `${m.name} просит подключиться на один раз`), h('p', {}, `Адрес ${m.addr}. Сверьте код: на том устройстве должны быть те же цифры.`),
      h('div', { class: 'code small' }, m.sas),
      h('div', { class: 'foot' }, h('button', { class: 'btn', onClick: close(() => call('resolve_guest', { req: m.req, accept: false })) }, 'Отклонить'), h('button', { class: 'btn primary', onClick: close(() => call('resolve_guest', { req: m.req, accept: true })) }, 'Принять')));
  } else if (m.kind === 'guestWait') {
    showDialog(h('h2', {}, `Ждём подтверждения`), h('p', {}, 'Хозяин устройства должен принять запрос. Код сверки на обоих экранах должен совпасть.'),
      h('div', { class: 'code small' }, m.sas),
      h('div', { class: 'foot' }, h('button', { class: 'btn', onClick: closeModal }, 'Скрыть')));
  } else if (m.kind === 'offer') {
    const t = m.transfer;
    showDialog(h('h2', {}, `${m.from} отправляет файлы`), h('p', {}, `${t.title}: ${t.files} ${plural(t.files, 'файл', 'файла', 'файлов')}, ${size(t.total)}.`),
      h('div', { class: 'foot' }, h('button', { class: 'btn', onClick: close(() => call('resolve_offer', { transfer: t.id, accept: false })) }, 'Отклонить'), h('button', { class: 'btn primary', onClick: close(() => call('resolve_offer', { transfer: t.id, accept: true })) }, 'Принять')));
  } else if (m.kind === 'share') renderShare(m);
}

/* «Поделиться» из другого приложения: осталось выбрать, куда. Список живой, устройства успевают подключиться */
function renderShare(m) {
  const { text, paths } = m.share;
  const link = !!text && isUrl(text);
  const peers = S.snap.peers.filter((p) => p.kind !== 'nearby');
  const send = async (p) => {
    closeModal();
    go({ t: 'peer', id: p.id });
    if (text) await call('send_text', { peer: p.id, text, open: !!m.open && p.kind === 'trusted' });
    else await sendPaths(p.id, paths);
  };
  const row = (p) => h('button', { class: `dev${p.connected ? ' on' : ''}`, disabled: !p.connected, onClick: () => send(p) },
    devIcon(p.os), h('span', { class: 'n' }, p.name), h('span', { class: 'lamp' }),
    h('span', { class: 's' }, p.connected ? 'На связи' : p.reachable ? 'Подключается' : 'Не в сети'));
  showDialog(h('h2', {}, text ? (link ? 'Отправить ссылку' : 'Отправить текст') : `Отправить ${paths.length} ${plural(paths.length, 'файл', 'файла', 'файлов')}`),
    text ? h('p', { class: 'preview' }, text.slice(0, 200)) : null,
    peers.length ? h('div', { class: 'share' }, ...peers.map(row)) : h('p', {}, 'Своих устройств пока нет. Подключите компьютер в списке «Рядом» и поделитесь ещё раз.'),
    link && peers.length ? h('label', { class: 'check' }, h('input', { type: 'checkbox', checked: m.open, onChange: (e) => { m.open = e.target.checked; } }), 'Сразу открыть там в браузере') : null,
    h('div', { class: 'foot' }, h('button', { class: 'btn', onClick: closeModal }, 'Не отправлять')));
}

/* Заметки */
async function loadNotes() { S.notes = await invoke('notes_list'); }
let noteTimer = null, noteDirty = false;
async function renderNotes() {
  await S.saving;
  await loadNotes();
  if (S.view.t !== 'notes') return;
  S.mounted = 'notes';
  if (S.view.id || narrow.matches) S.noteId = S.view.id ?? null;
  if (!S.notes.find((n) => n.id === S.noteId)) S.noteId = narrow.matches ? null : S.notes[0]?.id ?? null;
  const list = h('div', { class: 'note-list', id: 'notelist' });
  const editor = h('div', { class: 'note-edit', id: 'noteedit' });
  $('#main').replaceChildren(h('div', { class: 'notes' + (S.noteId ? ' open' : '') }, list, editor));
  renderNoteList(); renderEditor();
}
function renderNoteList() {
  const list = $('#notelist'); if (!list) return;
  list.replaceChildren(h('div', { class: 'note-head' }, h('h1', {}, 'Заметки'), h('button', { class: 'btn', onClick: newNote }, 'Новая')),
    ...S.notes.map((n) => h('button', { class: 'note-row', 'aria-current': n.id === S.noteId ? 'true' : 'false', onClick: () => { if (narrow.matches) return go({ t: 'notes', id: n.id }); flushNote(); S.noteId = n.id; renderNoteList(); renderEditor(); } },
      h('b', {}, n.title || 'Без названия'), h('small', {}, n.body.slice(0, 60) || clock(n.updatedAt)))),
    S.notes.length || !narrow.matches ? '' : h('p', { class: 'rail-empty' }, 'Заметки сами появляются на всех ваших постоянных устройствах. Нажмите «Новая», чтобы начать.'));
}
function renderEditor() {
  const box = $('#noteedit'); if (!box) return;
  const n = S.notes.find((x) => x.id === S.noteId);
  if (!n) {
    box.replaceChildren(h('p', { class: 'feed-empty' }, 'Заметки сами появляются на всех ваших постоянных устройствах. Нажмите «Новая», чтобы начать.'));
    return;
  }
  const title = h('input', { id: 'ntitle', value: n.title, placeholder: 'Название', 'aria-label': 'Название заметки', onInput: noteChanged });
  const body = h('textarea', { id: 'nbody', placeholder: 'Текст заметки', 'aria-label': 'Текст заметки', onInput: noteChanged });
  body.value = n.body;
  box.replaceChildren(title, body, h('div', { class: 'note-foot' }, h('span', { id: 'nstate' }, `Изменена ${clock(n.updatedAt)}`),
    h('button', { class: 'btn danger', onClick: async () => { clearTimeout(noteTimer); noteDirty = false; await call('note_delete', { id: n.id }); S.noteId = null; if (S.view.id) back(); else renderNotes(); } }, 'Удалить')));
}
function noteChanged() {
  noteDirty = true;
  clearTimeout(noteTimer);
  noteTimer = setTimeout(flushNote, 500);
}
async function flushNote() {
  clearTimeout(noteTimer);
  // Полей нет: редактор уже закрыт. Сохранить сейчас значило бы стереть заметку.
  if (!noteDirty || !S.noteId || !$('#nbody')) return;
  noteDirty = false;
  const title = $('#ntitle').value; const body = $('#nbody').value;
  const n = await call('note_save', { id: S.noteId, title, body });
  const i = S.notes.findIndex((x) => x.id === n.id);
  if (i >= 0) S.notes[i] = n;
  renderNoteList();
  const st = $('#nstate'); if (st) st.textContent = 'Сохранено';
}
async function newNote() {
  await flushNote();
  const n = await call('note_save', { id: null, title: '', body: '' });
  S.noteId = n.id;
  if (narrow.matches) return go({ t: 'notes', id: n.id });
  await renderNotes();
  $('#ntitle')?.focus();
}

/* Гость по QR */
function renderGuest() {
  S.mounted = 'guest';
  const g = S.snap.guest;
  if (!g) {
    $('#main').replaceChildren(h('div', { class: 'pad' },
      h('h1', { class: 'title' }, 'Гость по QR-коду'),
      h('p', { class: 'lead' }, 'Телефон или чужой ноутбук подключается без приложения: наводит камеру на код и открывает страницу в браузере. Можно забирать файлы отсюда и загружать свои.'),
      h('p', { class: 'lead' }, 'Страница работает 30 минут и только на первом открывшем её устройстве.'),
      h('div', { style: 'margin-top:20px;display:flex;flex-wrap:wrap;gap:8px' },
        h('button', { class: 'btn primary', onClick: () => call('guest_web_start', { paths: [], ip: null }) }, 'Показать QR-код'),
        h('button', { class: 'btn', onClick: pickAndStart }, 'Выбрать файлы и показать'))));
    return;
  }
  const left = Math.max(0, Math.round((g.expiresAt - Date.now()) / 60000));
  const textInput = h('input', { class: 'input', placeholder: 'Текст для гостя', 'aria-label': 'Текст для гостя' });
  const sendText = () => { if (textInput.value) { call('guest_web_text', { text: textInput.value }); textInput.value = ''; } };
  textInput.addEventListener('keydown', (e) => { if (e.key === 'Enter') sendText(); });
  const qr = h('div', { class: 'qr' }); qr.innerHTML = g.qrSvg;
  const row = (a, b, ...acts) => h('div', { class: 'list-row' }, h('span', {}, a), acts.length ? h('span', { class: 'row-acts' }, b, ...acts) : h('span', {}, b));
  const act = (label, fn) => h('button', { onClick: fn }, label);
  const receivedRow = (r) => r.finished
    ? row(r.name, size(r.size), act(REVEAL, () => call('reveal', { path: r.path })))
    : row(r.name, `${size(r.done)} из ${size(r.size)}`);
  const textRow = (t) => isUrl(t.text)
    ? row(t.text, t.fromGuest ? 'от гостя' : 'от вас', act('Открыть', () => call('open_url', { url: t.text.trim() })))
    : row(t.text, t.fromGuest ? 'от гостя' : 'от вас');
  $('#main').replaceChildren(h('div', { class: 'pad' },
    h('h1', { class: 'title' }, 'Гость по QR-коду'),
    h('p', { class: 'lead' }, g.claimedBy ? `Страницу открыло устройство ${g.claimedBy}. Другие уже не войдут.` : 'Наведите камеру телефона на код.'),
    h('div', { class: 'guest' },
      h('div', {}, qr, h('p', { class: 'url' }, g.url),
        h('p', { class: 'warn' }, 'Данные идут по сети без шифрования. Не передавайте так пароли и документы.')),
      h('div', {},
        h('div', { class: 'sec' }, h('h3', {}, 'Гость может скачать'),
          ...(g.files.length ? g.files.map((f) => row(f.name, size(f.size))) : [h('p', { class: 'lead' }, phone ? 'Пока ничего. Добавьте файлы.' : 'Пока ничего. Добавьте файлы или перетащите их сюда.')]),
          h('button', { class: 'btn', style: 'margin-top:8px', onClick: pickAndAdd }, 'Добавить файлы')),
        h('div', { class: 'sec' }, h('h3', {}, 'Получено от гостя'),
          ...(g.received.length ? g.received.map(receivedRow) : [h('p', { class: 'lead' }, 'Пока ничего.')]),
          h('div', { style: 'margin-top:10px;display:flex;flex-direction:column;gap:8px;align-items:flex-start' },
            batchToggle('Каждую пачку — в отдельную папку с датой и временем', 'Значение по умолчанию для страницы гостя, там его можно переключить'),
            h('button', { class: 'btn', onClick: () => call('open_downloads') }, 'Открыть папку загрузок'))),
        h('div', { class: 'sec' }, h('h3', {}, 'Текст'),
          ...g.texts.map(textRow),
          h('div', { class: 'pathrow', style: 'margin-top:8px' }, textInput, h('button', { class: 'btn', onClick: sendText }, 'Отправить'))),
        h('div', { class: 'sec', style: 'display:flex;gap:12px;align-items:center' },
          h('button', { class: 'btn danger', onClick: () => call('guest_web_stop') }, 'Закрыть страницу'),
          h('span', { class: 'lead', style: 'margin:0' }, left > 0 ? `Закроется сама через ${left} мин` : 'Закроется, когда закончится передача'))))));
}
async function pickAndStart() {
  const paths = await pickPaths(false);
  if (paths.length) call('guest_web_start', { paths, ip: null });
}
async function pickAndAdd() {
  const paths = await pickPaths(false);
  if (paths.length) call('guest_web_add', { paths });
}

/* Настройки */
/* MCP: ИИ-клиент сам запускает kopir --mcp, от нас нужны только команда или настройки с верным путём */
function aiSection() {
  const command = `claude mcp add --scope user kopir -- "${S.appPath}" --mcp`;
  const config = JSON.stringify({ mcpServers: { kopir: { command: S.appPath, args: ['--mcp'] } } }, null, 2);
  const copy = (text, done) => call('copy_text', { text }).then(() => toast(done));
  return h('section', {}, h('h3', {}, 'Подключить к ИИ'),
    h('p', { class: 'lead' }, 'ИИ на этом компьютере сможет отправлять файлы, текст и ссылки на ваши устройства. Например: «Скинь отчёт на ноутбук».'),
    h('p', { class: 'lead' }, 'Для Claude Code выполните команду в терминале и перезапустите его:'),
    h('code', { class: 'cmd' }, command),
    h('div', { class: 'cmd-acts' },
      h('button', { class: 'btn', onClick: () => copy(command, 'Команда скопирована') }, 'Скопировать команду'),
      h('button', { class: 'btn', onClick: () => copy(config, 'Настройки скопированы') }, 'Настройки для другого клиента')),
    h('p', { class: 'lead', style: 'font-size:13.5px' }, 'Другому клиенту с поддержкой MCP вставьте настройки в его файл конфигурации. При отправке Көпір должен быть запущен, можно в трее.'));
}
async function renderSettings() {
  S.mounted = 'settings';
  try { S.autostart = await invoke('get_autostart'); } catch { S.autostart = false; }
  if (phone) S.batteryOk = await invoke('battery_ok'); else S.appPath ??= await invoke('app_path');
  if (S.view.t !== 'settings') return;
  const s = S.snap;
  const set = setSettings;
  const check = (label, key) => h('label', { class: 'check' }, h('input', { type: 'checkbox', checked: s.settings[key], onChange: (e) => set({ [key]: e.target.checked }) }), label);
  const name = h('input', { class: 'input', value: s.settings.name, maxlength: 40, onChange: (e) => set({ name: e.target.value }) });
  const dl = h('input', { class: 'input', value: s.settings.downloadDir, readonly: true });
  const addrs = s.addrs.map((a) => `${a.ip} (${a.interface})`).join(', ') || 'нет';
  $('#main').replaceChildren(h('div', { class: 'pad' },
    h('h1', { class: 'title' }, 'Настройки'),
    h('div', { class: 'form' },
      h('section', {},
        h('label', { class: 'line' }, h('span', {}, 'Имя этого устройства'), name),
        phone ? h('div', { class: 'folder' }, h('span', {}, 'Полученные файлы лежат в «Загрузки/Kopir».'), h('button', { class: 'btn', onClick: () => call('open_downloads') }, 'Открыть папку'))
        : h('label', { class: 'line' }, h('span', {}, 'Папка для полученных файлов'), h('div', { class: 'pathrow' }, dl,
          h('button', { class: 'btn', onClick: async () => { const r = await dialogApi.open({ directory: true }); if (r) { dl.value = r; set({ downloadDir: r }); } } }, 'Выбрать')))),
      phone && !S.batteryOk ? h('section', {}, h('h3', {}, 'Работа в фоне'),
        h('p', { class: 'warn' }, 'Android экономит батарею и может усыплять Көпір. Тогда связь рвётся, когда экран выключен.'),
        h('button', { class: 'btn primary', style: 'margin-top:12px', onClick: () => call('ask_battery') }, 'Разрешить работу в фоне')) : null,
      h('section', {}, h('div', { class: 'checks' },
        check('Показывать это устройство в сети', 'visible'),
        check('Принимать файлы со своих устройств без вопроса', 'autoAccept'),
        check('Показывать уведомления', 'notifications'),
        phone ? check('Держать связь при выключенном экране. Батарея садится быстрее', 'keepAwake') : check('Сворачивать в трей при закрытии окна', 'closeToTray'),
        h('label', { class: 'check' }, h('input', { type: 'checkbox', checked: S.autostart, onChange: (e) => call('set_autostart', { on: e.target.checked }) }), phone ? 'Запускать после перезагрузки телефона' : 'Запускать вместе с системой'))),
      phone ? null : aiSection(),
      h('section', {}, h('h3', {}, 'Сеть'),
        h('dl', { class: 'kv' },
          h('dt', {}, 'Адреса'), h('dd', {}, addrs),
          h('dt', {}, 'Порт'), h('dd', {}, String(s.port)),
          h('dt', {}, 'Отпечаток'), h('dd', {}, s.shortId),
          h('dt', {}, 'Версия'), h('dd', {}, s.version)),
        h('button', { class: 'btn', style: 'margin-top:12px', onClick: () => { call('refresh', { scan: true }); toast('Проверяю адреса в подсети'); } }, 'Найти устройства перебором'),
        h('p', { class: 'lead', style: 'font-size:13.5px' }, 'Для сетей, где роутер режет широковещание. Отправляет короткий запрос на все адреса вашей подсети.')),
      phone ? h('section', {}, h('button', { class: 'btn danger', onClick: () => call('quit_app') }, 'Выключить Көпір'),
        h('p', { class: 'lead', style: 'font-size:13.5px' }, 'Связь прервётся, пока не откроете приложение снова.')) : null)));
}

/* События ядра */
async function refreshSnap() {
  S.snap = await invoke('get_snapshot');
  renderRail();
  if (S.view.t === 'peer') renderMain();
  else if (S.view.t === 'home' || S.mounted === 'home') renderHome();
  if (S.modal?.kind === 'share') setModal(S.modal);
}

T.event.listen('kopir', ({ payload }) => onEvent(payload));
function onEvent(e) {
  switch (e.type) {
    case 'changed': refreshSnap(); break;
    case 'timeline':
      if (S.view.t === 'peer' && S.view.id === e.item.peer && !S.timeline.some((x) => x.id === e.item.id)) {
        S.timeline.push(e.item);
        const f = $('#feed');
        if (f) { f.querySelector('.feed-empty')?.remove(); f.append(itemEl(e.item)); f.scrollTop = f.scrollHeight; }
      }
      break;
    case 'transfer': onTransfer(e.transfer); break;
    case 'pairShowCode': queueModal({ kind: 'showCode', ...e }); break;
    case 'pairEnterCode': setModal({ kind: 'enterCode', req: e.req, name: S.reqNames[e.req] || e.name, left: e.attemptsLeft, wrong: e.wrong }); break;
    case 'pairDone':
      dropModal(e.req);
      if (e.ok) toast(`${e.name} подключён`); else if (e.reason) toast(e.reason, true);
      refreshSnap().then(() => { if (e.ok && e.peer && S.reqNames[e.req]) go({ t: 'peer', id: e.peer }); });
      break;
    case 'guestRequest': queueModal({ kind: 'guestAsk', ...e }); break;
    case 'guestWaiting': setModal({ kind: 'guestWait', req: e.req, sas: e.sas }); break;
    case 'guestDone':
      dropModal(e.req);
      if (!e.ok && e.reason) toast(e.reason, true);
      refreshSnap().then(() => { if (e.ok && e.peer && S.reqNames[e.req]) go({ t: 'peer', id: e.peer }); });
      break;
    case 'offer': queueModal({ kind: 'offer', req: e.transfer.id, transfer: e.transfer, from: e.fromName }); break;
    case 'notesChanged':
      if (S.view.t === 'notes') {
        loadNotes().then(() => {
          renderNoteList();
          const a = document.activeElement;
          if (a?.id !== 'ntitle' && a?.id !== 'nbody') renderEditor();
        });
      }
      break;
    case 'unpaired': toast(`${e.name} разорвал сопряжение`); break;
    case 'guestWeb':
      if (S.snap) { S.snap.guest = e.info; renderRail(); if (S.view.t === 'guest') renderGuest(); }
      break;
    default:
  }
}

/* Телефон: с чем открыли приложение, возврат из фона, системная кнопка «Назад» */
async function takeLaunch(first) {
  const l = await invoke('take_launch');
  if (first) l.pending.forEach(onEvent);
  if (l.openPeer && peer(l.openPeer)) go({ t: 'peer', id: l.openPeer });
  if (l.share) queueModal({ kind: 'share', share: l.share });
}
if (phone) {
  T.event.listen('kopir-launch', () => { if (S.snap) takeLaunch(false); });
  document.addEventListener('visibilitychange', async () => {
    if (document.hidden) return flushNote();
    if (!S.snap) return;
    // Пока окно было спрятано, ход передач в него не приходил.
    if (S.view.t === 'peer') S.mounted = null;
    await refreshSnap();
    if (S.view.t === 'settings') renderSettings();
  });
  addEventListener('popstate', (e) => {
    if (S.modal) {
      history.pushState({ v: S.view }, '');
      if (S.modal.kind === 'plain' || S.modal.kind === 'share') closeModal();
      return;
    }
    show(e.state?.v || { t: 'home' });
  });
}

/* Перетаскивание файлов из системы */
if (!phone) T.webview.getCurrentWebview().onDragDropEvent(({ payload: p }) => {
  const canPeer = S.view.t === 'peer' && peer(S.view.id)?.connected;
  const canGuest = S.view.t === 'guest' && S.snap?.guest;
  const ok = canPeer || canGuest;
  const box = $('#droptarget');
  if (p.type === 'enter' || p.type === 'over') {
    box.hidden = !ok;
    if (p.type === 'enter' && ok) $('#droptext').textContent = canPeer ? `Отправить на ${peer(S.view.id).name}` : 'Отдать гостю';
  } else if (p.type === 'drop') {
    box.hidden = true;
    if (canPeer) sendPaths(S.view.id, p.paths);
    else if (canGuest) call('guest_web_add', { paths: p.paths });
    else if (p.paths?.length) toast('Сначала выберите подключённое устройство', true);
  } else box.hidden = true;
});

document.addEventListener('contextmenu', (e) => { if (!e.target.closest('textarea,input,.bubble')) e.preventDefault(); });

(async function init() {
  S.snap = await invoke('get_snapshot');
  const first = S.snap.peers.find((p) => p.connected);
  if (phone) history.replaceState(null, '');
  show(first && !narrow.matches? { t: 'peer', id: first.id } : { t: 'home' });
  if (phone) takeLaunch(true);
})();

window.__kopirState = S;
