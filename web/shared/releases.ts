export interface ClientRelease {
  version: string;
  channel: 'stable' | 'development';
  packages: ClientPackage[];
}

interface ClientPackage {
  platform: 'windows' | 'macos' | 'ubuntu';
  arch: string;
  minimum_os: string;
  filename: string;
  bytes: number;
  sha256: string;
  url: string;
}

const instructions = {
  windows: '完整解压 ZIP，双击 Matrix Remote Desktop.exe。',
  macos: '解压 ZIP，把应用移到「应用程序」文件夹，再双击 Connect.mrdconnect。',
  ubuntu: '安装 DEB，从应用菜单打开 Matrix Remote Desktop。',
};

export function renderRelease(root: HTMLElement, release: ClientRelease | null, allowCopy = false) {
  if (!release) {
    root.textContent = '客户端发布包准备中。';
    return;
  }

  const fragment = document.createDocumentFragment();
  if (release.channel === 'development') {
    const notice = document.createElement('p');
    notice.className = 'release-state';
    notice.textContent = '开发预览包，仅用于测试连接。';
    fragment.append(notice);
  }
  for (const asset of release.packages) {
    const url = new URL(asset.url);
    if (url.protocol !== 'https:') continue;
    const item = document.createElement('article');
    const heading = document.createElement('h3');
    const cpu = { arm64: 'Apple Silicon', x86_64: 'Intel' }[asset.arch] ?? asset.arch;
    heading.textContent = `${asset.minimum_os} · ${cpu}`;
    const detail = document.createElement('p');
    detail.className = 'muted';
    detail.textContent = instructions[asset.platform];
    const actions = document.createElement('div');
    actions.className = 'package-actions';
    const download = document.createElement('a');
    download.className = 'button';
    download.href = url.href;
    download.textContent = `下载 · v${release.version}`;
    download.setAttribute('aria-label', `下载 ${heading.textContent} 客户端 v${release.version}`);
    actions.append(download);
    if (allowCopy) {
      const share = document.createElement('button');
      share.type = 'button';
      share.textContent = '复制链接';
      share.addEventListener('click', async () => {
        try {
          await navigator.clipboard.writeText(url.href);
          share.textContent = '已复制';
        } catch {
          share.textContent = '复制失败';
        }
      });
      actions.append(share);
    }
    item.append(heading, detail, actions);
    fragment.append(item);
  }
  root.replaceChildren(fragment);
}
