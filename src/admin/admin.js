'use strict';

const REFRESH_EVERY = 15_000;
/** Below, a push service may just have had a bad minute. */
const MANY_FAILURES = 3;
const ALMOST_FULL = 0.8;

const STATES = [
  ['scheduled', 'Waiting', 'No message is waiting.'],
  ['failed', 'Failed', 'No message failed.'],
  ['published', 'Sent', 'No message was sent in the last 30 days.'],
  ['cancelled', 'Cancelled', 'No message was cancelled.'],
];

const $ = (id) => document.getElementById(id);

let overview = null;
let shown = 'scheduled';
let pages = 1;

/** Text only goes in as text: some of it comes from strangers. */
function element(tag, properties = {}, ...children) {
  const made = Object.assign(document.createElement(tag), properties);
  made.append(...children.filter((child) => child !== null));
  return made;
}

const numbers = new Intl.NumberFormat('en');
const dates = new Intl.DateTimeFormat('en', { dateStyle: 'medium', timeStyle: 'short', hourCycle: 'h23' });
const date = (seconds) => dates.format(new Date(seconds * 1000));
const count = (value, one, many) => `${numbers.format(value)} ${value === 1 ? one : many}`;

function size(bytes) {
  const units = ['B', 'KB', 'MB', 'GB', 'TB'];
  let unit = 0;
  while (bytes >= 1000 && unit < units.length - 1) {
    bytes /= 1000;
    unit += 1;
  }
  return `${numbers.format(Math.round(bytes * 10) / 10)} ${units[unit]}`;
}

const sentence = (text) => `${text[0].toUpperCase()}${text.slice(1)}.`;

class LoggedOut extends Error {}

async function call(method, path, { body, headers = {} } = {}) {
  let answer;
  try {
    answer = await fetch(`/admin/api/${path}`, {
      method,
      headers: {
        'X-Requested-With': 'admin',
        ...(body ? { 'Content-Type': 'application/json' } : {}),
        ...headers,
      },
      body: body && JSON.stringify(body),
    });
  } catch {
    throw new Error('The server does not answer. This page tries again by itself.');
  }
  if (answer.status === 204) return null;
  const content = await answer.json().catch(() => ({}));
  if (answer.status === 401 && path !== 'login') throw new LoggedOut();
  if (!answer.ok) throw new Error(sentence(content.error ?? `the server answered ${answer.status}`));
  return content;
}

async function logIn() {
  if (!window.nostr) {
    throw new Error('No signer found in this browser. Install a Nostr extension such as nos2x or Alby, then reload this page.');
  }
  const event = await window.nostr.signEvent({
    kind: 27235,
    created_at: Math.floor(Date.now() / 1000),
    tags: [['u', `${location.origin}/admin/api/login`], ['method', 'POST']],
    content: '',
  });
  const token = btoa(String.fromCharCode(...new TextEncoder().encode(JSON.stringify(event))));
  await call('POST', 'login', { headers: { Authorization: `Nostr ${token}` } });
}

function problemsOf({ problems, relay, push, files }) {
  const found = problems.map((problem) => `${sentence(problem)} The log says more.`);
  const full = (what, { bytes, max_bytes: max }) => {
    if (bytes >= max * ALMOST_FULL) {
      found.push(`${what} use ${size(bytes)} of ${size(max)}. Past it, the server refuses new ones.`);
    }
  };
  if (relay) {
    full('Messages', relay.messages);
    full('Data of apps', relay.data);
  }
  if (files) full('Files', files.files);
  for (const { host, failures, status } of push?.failing ?? []) {
    if (failures >= MANY_FAILURES) {
      const answer = status ? `answered ${status}` : 'did not answer';
      found.push(`The push service ${host} ${answer} ${numbers.format(failures)} times in a row.`);
    }
  }
  for (const { host, failures } of relay?.failing ?? []) {
    if (failures >= MANY_FAILURES) {
      found.push(`The push server ${host} failed ${numbers.format(failures)} times in a row.`);
    }
  }
  return found;
}

function copyButton(text) {
  const button = element('button', { type: 'button', className: 'quiet', textContent: 'Copy' });
  button.addEventListener('click', async () => {
    await navigator.clipboard.writeText(text);
    button.textContent = 'Copied';
    setTimeout(() => { button.textContent = 'Copy'; }, 1500);
  });
  return button;
}

function room({ bytes, max_bytes: max }) {
  const label = `${size(bytes)} of ${size(max)}`;
  const bar = element('progress', { value: bytes, max, ariaLabel: 'Space used' });
  return element('div', { className: bytes >= max * ALMOST_FULL ? 'room low' : 'room' }, bar, label);
}

function service(name, address, text, stored) {
  const details = address === null
    ? element('div', {}, element('p', { className: 'address', textContent: 'Turned off in the configuration' }))
    : element('div', {},
      element('p', { textContent: text }),
      stored ? room(stored) : null,
      element('div', { className: 'address' }, element('span', { textContent: address, title: address }), copyButton(address)));
  return element('div', { className: 'service' }, element('h2', { textContent: name }), details);
}

function servicesOf({ relay, push, scheduler, files, turn }) {
  const waiting = scheduler?.jobs.scheduled ?? 0;
  const next = waiting ? `, the next one on ${date(scheduler.next_due)}` : '';
  const failed = scheduler?.failed_today ? ` ${count(scheduler.failed_today, 'message', 'messages')} could not be sent in the last 24 hours.` : '';
  return [
    service('Inbox relay', relay?.url ?? null, relay && `${count(relay.inboxes, 'person has', 'people have')} an inbox here, with ${count(relay.messages.count, 'message', 'messages')} kept for ${relay.retention_days} days at most. The data that apps keep here takes ${size(relay.data.bytes)} of ${size(relay.data.max_bytes)}. ${relay.push_subscriptions ? count(relay.push_subscriptions, 'device gets', 'devices get') : 'No device gets'} notifications.`, relay?.messages),
    service('Files', files?.url ?? null, files && `${count(files.files.count, 'file', 'files')}, kept for ${files.retention_days} days.`, files?.files),
    service('Scheduler', scheduler?.address ?? null, `${count(waiting, 'message', 'messages')} to send later${next}.${failed}`),
    service('Push server', push?.url ?? null, push && (push.pending ? `${count(push.pending, 'notification', 'notifications')} on the way.` : 'No notification is waiting.')),
    service('Relay of calls', turn?.url ?? null, turn && `${turn.relays ? `${count(turn.relays, 'relay', 'relays')} of ${numbers.format(turn.max_relays)}` : 'No relay'} in use. ${size(turn.bytes)} carried since the start.`),
  ];
}

/** Asks for a second click, since there is no way back. */
function finalButton(label, question, action) {
  const button = element('button', { type: 'button', className: 'quiet', textContent: label });
  let timer = null;
  button.addEventListener('click', () => {
    if (timer === null) {
      button.textContent = question;
      button.classList.add('sure');
      timer = setTimeout(() => {
        button.textContent = label;
        button.classList.remove('sure');
        timer = null;
      }, 4000);
      return;
    }
    clearTimeout(timer);
    button.classList.remove('sure');
    act(button, action);
  });
  return button;
}

async function act(button, action) {
  button.disabled = true;
  try {
    await action();
    await refresh();
  } catch (error) {
    fail(error);
  } finally {
    button.disabled = false;
  }
}

function jobRow(job) {
  const relays = job.relays.map((url) => url.replace(/^wss?:\/\//, '').replace(/\/$/, '')).join(', ');
  let action = '';
  if (job.state === 'scheduled') {
    action = finalButton('Cancel', 'Cancel for good', () => call('POST', `jobs/${job.id}/cancel`));
  } else if (job.state === 'failed') {
    action = element('button', { type: 'button', className: 'quiet', textContent: 'Try again' });
    action.addEventListener('click', () => act(action, () => call('POST', `jobs/${job.id}/retry`)));
  }
  return element('tr', {},
    element('td', { textContent: date(job.due) }),
    element('td', {},
      element('p', { textContent: relays }),
      job.error && job.state === 'failed' ? element('p', { className: 'error', textContent: job.error }) : null),
    element('td', {}, action));
}

async function showJobs() {
  const rows = [];
  let after = '';
  let next = null;
  for (let page = 0; page < pages; page += 1) {
    const answer = await call('GET', `jobs?state=${shown}${after}`);
    rows.push(...answer.jobs);
    next = answer.next;
    if (!next) break;
    after = `&after=${encodeURIComponent(next)}`;
  }
  const body = $('jobs').tBodies[0];
  // A button that waits for its second click must stay in place.
  if (body.querySelector('.sure')) return;
  body.replaceChildren(...rows.map(jobRow));
  $('jobs').hidden = rows.length === 0;
  $('no-jobs').hidden = rows.length > 0;
  $('no-jobs').textContent = STATES.find(([state]) => state === shown)[2];
  $('more').hidden = !next;
}

function showStates(jobs) {
  const buttons = STATES.map(([state, label]) => {
    const total = jobs[state] ?? 0;
    const button = element('button', {
      type: 'button',
      className: 'quiet',
      textContent: total ? `${label} (${numbers.format(total)})` : label,
      ariaPressed: String(state === shown),
    });
    button.dataset.state = state;
    button.addEventListener('click', () => {
      shown = state;
      pages = 1;
      showStates(jobs);
      $('states').querySelector(`[data-state="${state}"]`).focus();
      $('jobs').tBodies[0].replaceChildren();
      showJobs().catch(fail);
    });
    return button;
  });
  const focused = $('states').contains(document.activeElement) && document.activeElement.dataset.state;
  $('states').replaceChildren(...buttons);
  if (focused) $('states').querySelector(`[data-state="${focused}"]`).focus();
}

function blockRow({ target, reason, at }) {
  const remove = element('button', { type: 'button', className: 'quiet', textContent: 'Unblock' });
  remove.addEventListener('click', () => act(remove, () => call('POST', 'blocks/remove', { body: { target } })));
  const since = `${reason ? `${reason}, since` : 'Since'} ${date(at)}`;
  return element('li', {},
    element('div', {}, element('p', { textContent: target }), element('p', { className: 'address', textContent: since })),
    remove);
}

function say(sentence, problems = []) {
  $('facet').classList.toggle('warns', problems.length > 0);
  if ($('state').textContent !== sentence) $('state').textContent = sentence;
  $('problems').replaceChildren(...problems.map((textContent) => element('li', { textContent })));
}

function fail(error) {
  if (error instanceof LoggedOut) {
    overview = null;
    say('Log in to look after this server');
    $('login').hidden = false;
    $('content').hidden = true;
    $('logout').hidden = true;
    return;
  }
  say('Something went wrong', [error.message]);
}

async function refresh() {
  overview = await call('GET', 'overview');
  const problems = problemsOf(overview);
  say(problems.length === 0 ? 'Everything works' : problems.length === 1 ? 'One thing needs a look' : `${problems.length} things need a look`, problems);
  $('login').hidden = true;
  $('content').hidden = false;
  $('logout').hidden = false;
  $('version').textContent = `iolite-server ${overview.version}, logged in as ${overview.npub.slice(0, 12)}...${overview.npub.slice(-4)}`;
  // Not under the pointer of someone about to copy an address.
  if (!$('services').contains(document.activeElement)) $('services').replaceChildren(...servicesOf(overview));
  $('blocks').replaceChildren(...overview.blocks.map(blockRow));
  $('scheduled').hidden = !overview.scheduler;
  if (overview.scheduler) {
    showStates(overview.scheduler.jobs);
    await showJobs();
  }
}

$('domain').textContent = location.host;

$('enter').addEventListener('click', async () => {
  $('login-error').textContent = '';
  $('enter').disabled = true;
  try {
    await logIn();
    await refresh();
  } catch (error) {
    if (error instanceof LoggedOut) fail(error);
    else $('login-error').textContent = error.message ?? String(error);
  } finally {
    $('enter').disabled = false;
  }
});

$('logout').addEventListener('click', async () => {
  await call('POST', 'logout').catch(() => {});
  fail(new LoggedOut());
});

$('more').addEventListener('click', () => {
  pages += 1;
  showJobs().catch(fail);
});

$('block').addEventListener('submit', async (event) => {
  event.preventDefault();
  const form = event.target;
  $('block-error').textContent = '';
  try {
    await call('POST', 'blocks', { body: Object.fromEntries(new FormData(form)) });
    form.reset();
    await refresh();
  } catch (error) {
    if (error instanceof LoggedOut) fail(error);
    else $('block-error').textContent = error.message;
  }
});

setInterval(() => {
  if (!document.hidden && overview) refresh().catch(fail);
}, REFRESH_EVERY);

refresh().catch(fail);
