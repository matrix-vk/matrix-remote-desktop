import '../../shared/style.css';
import { renderRelease, type ClientRelease } from '../../shared/releases';

interface Summary {
  health: 'packages_pending' | 'ready' | 'development';
  display_name: string;
  version: string;
  online_clients: number;
  active_sessions: number;
  transfer_bytes: number;
  download_page: string;
  release: ClientRelease | null;
}

const platformNames = { windows: 'Windows', macos: 'macOS', ubuntu: 'Ubuntu' };
const activityNames = { idle: '空闲', pending: '等待确认', viewing: '仅查看', controlling: '远程控制' };

interface Client {
  anonymous_id: string;
  platform: keyof typeof platformNames;
  version: string;
  connection: 'online' | 'offline';
  activity: keyof typeof activityNames;
  transferring: boolean;
  updated_at: string;
}

interface ClientPage {
  clients: Client[];
  page: number;
  page_size: number;
  total: number;
}

const state = document.getElementById('instance-state')!;
const link = document.querySelector<HTMLAnchorElement>('#download-link')!;
const filters = document.querySelector<HTMLFormElement>('#filters')!;
const rows = document.getElementById('clients')!;
const info = document.getElementById('page-info')!;
const prev = document.querySelector<HTMLButtonElement>('#previous')!;
const next = document.querySelector<HTMLButtonElement>('#next')!;
const minute = new Intl.DateTimeFormat('zh-CN', { dateStyle: 'short', timeStyle: 'short' });
const bytes = new Intl.NumberFormat('zh-CN', { style: 'unit', unit: 'byte' });
let page = 1;
let request: AbortController | undefined;
let previousRelease: string | undefined;

const healthLabels = {
  packages_pending: '等待客户端发布包',
  ready: '客户端发布包已就绪',
  development: '开发预览',
};

async function get<T>(url: string, signal: AbortSignal): Promise<T> {
  const response = await fetch(url, { signal, cache: 'no-store' });
  if (!response.ok) throw new Error(`HTTP ${response.status}`);
  return response.json() as Promise<T>;
}

async function refresh() {
  request?.abort();
  const controller = new AbortController();
  request = controller;
  const query = new URLSearchParams({ page: String(page) });
  for (const [name, value] of new FormData(filters)) {
    if (typeof value === 'string' && value) query.set(name, value);
  }

  try {
    const signal = AbortSignal.any([controller.signal, AbortSignal.timeout(8_000)]);
    const [summary, clients] = await Promise.all([
      get<Summary>('/admin/api/v1/summary', signal),
      get<ClientPage>(`/admin/api/v1/clients?${query}`, signal),
    ]);
    if (controller.signal.aborted) return;
    document.getElementById('instance-name')!.textContent = summary.display_name;
    document.getElementById('online')!.textContent = String(summary.online_clients);
    document.getElementById('sessions')!.textContent = String(summary.active_sessions);
    document.getElementById('transfer')!.textContent = bytes.format(summary.transfer_bytes);
    state.textContent = `服务端 v${summary.version} · ${healthLabels[summary.health]}`;
    const download = new URL(summary.download_page);
    if (download.protocol === 'https:') {
      link.href = download.href;
      link.hidden = false;
    }
    const release = JSON.stringify(summary.release);
    if (release !== previousRelease) {
      renderRelease(document.getElementById('packages')!, summary.release, true);
      previousRelease = release;
    }
    renderClients(clients);
  } catch {
    if (!controller.signal.aborted) state.textContent = '无法刷新实例状态，等待重试。';
  } finally {
    if (request === controller) request = undefined;
  }
}

function renderClients(result: ClientPage) {
  const fragment = document.createDocumentFragment();
  for (const client of result.clients) {
    const row = document.createElement('tr');
    const cells = [
      client.anonymous_id,
      platformNames[client.platform],
      client.version,
      client.connection === 'online' ? '在线' : '离线',
      activityNames[client.activity] + (client.transferring ? ' · 正在传输' : ''),
      minute.format(new Date(client.updated_at)),
    ];
    for (const value of cells) row.insertCell().textContent = value;
    fragment.append(row);
  }
  if (!result.clients.length) {
    const row = document.createElement('tr');
    const cell = row.insertCell();
    cell.colSpan = 6;
    cell.textContent = '暂无符合条件的客户端。';
    fragment.append(row);
  }
  rows.replaceChildren(fragment);
  page = result.page;
  info.textContent = `共 ${result.total} 台 · 第 ${page} 页`;
  prev.disabled = page <= 1;
  next.disabled = page * result.page_size >= result.total;
}

filters.addEventListener('submit', (event) => event.preventDefault());
filters.addEventListener('change', () => { page = 1; void refresh(); });
prev.addEventListener('click', () => { page--; void refresh(); });
next.addEventListener('click', () => { page++; void refresh(); });
void refresh();
window.setInterval(() => { if (!request) void refresh(); }, 3_000);
