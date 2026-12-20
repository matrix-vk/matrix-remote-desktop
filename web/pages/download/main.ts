import '../../shared/style.css';
import { renderRelease, type ClientRelease } from '../../shared/releases';

interface InstanceInfo {
  display_name: string;
  release_version: string;
}

const state = document.getElementById('instance-state')!;
const packages = document.getElementById('packages')!;

async function readJson<T>(path: string, signal: AbortSignal): Promise<T> {
  const response = await fetch(path, { cache: 'no-store', signal });
  if (!response.ok) throw new Error(`HTTP ${response.status}`);
  return response.json() as Promise<T>;
}

async function loadInstance() {
  try {
    const signal = AbortSignal.timeout(8_000);
    const [info, release] = await Promise.all([
      readJson<InstanceInfo>('/api/v1/instance', signal),
      readJson<ClientRelease | null>('/api/v1/releases', signal),
    ]);
    state.textContent = info.display_name;
    renderRelease(packages, release);
  } catch {
    state.textContent = '暂时无法读取实例信息和发布包。';
    packages.replaceChildren();
  }
}

void loadInstance();
