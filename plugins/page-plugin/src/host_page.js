(function () {
'use strict';
var frame = document.getElementById('page'), bar = document.getElementById('bar');
var version = document.body.dataset.version, origin = new URL(frame.dataset.src).origin;
frame.addEventListener('load', function () { frame.focus(); });
frame.src = frame.dataset.src + location.hash;
new EventSource('../events').addEventListener('version', function (event) {
  if (event.data !== version) location.href = '../' + event.data + '/';
});
// Notices wait their turn: one the reader sees stays until the reader closes it.
var notices = [];
function notify(text, href) {
  var last = notices[notices.length - 1];
  if (notices.length >= 8 || (last && last.text === text && last.href === href)) return;
  notices.push({ text: text, href: href });
  if (notices.length === 1) show();
}
function show() {
  var notice = notices[0];
  bar.hidden = !notice;
  if (!notice) return;
  bar.replaceChildren(notice.text);
  if (notice.href) {
    var link = document.createElement('a');
    link.textContent = notice.href;
    if (/^https?:/.test(notice.href)) link.target = '_blank';
    link.rel = 'noopener noreferrer';
    // Not a link until the reader could see it, so that no click meant for another place opens it.
    setTimeout(function () { link.href = notice.href; }, 500);
    bar.append(link);
  }
  var close = document.createElement('button');
  close.type = 'button';
  close.textContent = 'Close';
  close.addEventListener('click', function () { notices.shift(); show(); frame.focus(); });
  bar.append(close);
}
// Whether the reader acts. It keeps a page from asking all the time.
function active() {
  return !navigator.userActivation || navigator.userActivation.isActive;
}
function propose(payload, answer) {
  if (!active()) return answer(false);
  Promise.resolve().then(function () {
    return fetch('../' + version + '/bridge', {
      method: 'POST', headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ method: 'send', payload: JSON.parse(payload) })
    });
  }).then(function (response) {
    notify(response.ok
      ? 'This page wrote a message. Read it in the terminal that shows its session, and send or discard it there.'
      : 'This page wrote a message, but no session took it.');
    answer(response.ok);
  }).catch(function () { answer(false); });
}
addEventListener('message', function (event) {
  var data = event.data;
  if (event.source !== frame.contentWindow || event.origin !== origin || !data) return;
  if (data.bcodePage === 'link' && active() && typeof data.href === 'string' && data.href.length <= 4096) {
    try {
      var url = new URL(data.href);
      if (/^(https?|mailto|tel):$/.test(url.protocol)) notify('Open this link? ', url.href);
    } catch (error) { /* not an address */ }
  } else if (data.bcodePage === 'send' && typeof data.payload === 'string') {
    var port = event.ports[0];
    propose(data.payload, function (taken) { if (port) port.postMessage(taken); });
  }
});
})();
