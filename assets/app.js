'use strict';
const filter = document.getElementById('filter');
if (filter) {
  filter.addEventListener('input', () => {
    const q = filter.value.toLowerCase();
    for (const row of document.querySelectorAll('tbody tr[data-text]'))
      row.hidden = !row.dataset.text.toLowerCase().includes(q);
  });
}
for (const form of document.querySelectorAll('form[data-confirm]'))
  form.addEventListener('submit', e => { if (!confirm(form.dataset.confirm)) e.preventDefault(); });

// ANSI colors become spans; every other escape sequence is dropped.
function render(target, text) {
  const parts = text.split(/\x1b\[([0-9;]*)m/);
  for (let i = 0; i < parts.length; i += 2) {
    const clean = parts[i].replace(/\x1b\[[0-9;?]*[A-Za-z]/g, '');
    if (!clean) continue;
    const span = document.createElement('span');
    for (const code of (parts[i - 1] || '').split(';'))
      if (/^(1|3[1-6])$/.test(code)) span.classList.add('c' + code);
    span.textContent = clean;
    target.appendChild(span);
  }
}

const log = document.getElementById('log');
if (log) {
  let offset = 0;
  const live = log.dataset.live === 'true';
  const fetchLog = async () => {
    try {
      const reply = await fetch(log.dataset.url + '?offset=' + offset);
      if (!reply.ok) return;
      const body = await reply.json();
      const follow = log.scrollTop + log.clientHeight >= log.scrollHeight - 30;
      render(log, body.data);
      offset = body.offset;
      if (follow) log.scrollTop = log.scrollHeight;
      if (body.data) return fetchLog();
      // Reload once when the run ends, to show the final state.
      if (body.done) { if (live) location.reload(); return; }
    } catch (e) { /* try again */ }
    setTimeout(fetchLog, 1500);
  };
  fetchLog();
}
