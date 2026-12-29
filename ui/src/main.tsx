import { applyCommon } from './common';
import { createOverlayScroll } from './components/scrollbar';
import { createToast } from './components/toast';
import { createAnnouncer, createFrame, setHidden, setText } from './dom';
import { listen, post } from './host';
import { t, type LabelKey } from './i18n';
import { Icon, NearMark } from './icons';
import { createControls } from './pages/controls';
import { createEmpty } from './pages/empty';
import { createUnsupported } from './pages/unsupported';
import { createEnhancement } from './pages/enhancement';
import { createFirstRun } from './pages/firstRun';
import { createHearing } from './pages/hearing';
import { createHome } from './pages/home';
import { createHotkeys } from './pages/hotkeys';
import { createLanguage } from './pages/language';
import { createLegal } from './pages/legal';
import { createMicModes } from './pages/micModes';
import { createMixer } from './pages/mixer';
import type { Ctx, Page, PageName } from './pages/page';
import { createPairGuide } from './pages/pairGuide';
import { createRestartNeeded } from './pages/restartNeeded';
import { createWindowsSettings } from './pages/windowsSettings';
import type { HostToMain } from './protocol';
import { apply, current, dirty, mark, type Section, store } from './state';

type Route = {
  create: (ctx: Ctx) => Page;
  title: LabelKey | null;
  parent: PageName | null;
};
type Built = { page: Page; renders: [Section, () => void][] };

const ROUTES: Record<PageName, Route> = {
  firstRun: { create: createFirstRun, title: null, parent: null },
  empty: { create: createEmpty, title: null, parent: null },
  unsupported: { create: createUnsupported, title: null, parent: null },
  restartNeeded: { create: createRestartNeeded, title: null, parent: null },
  home: { create: createHome, title: null, parent: null },
  controls: { create: createControls, title: 'controls.title', parent: 'home' },
  hearing: { create: createHearing, title: 'hearing.title', parent: 'home' },
  windows: {
    create: createWindowsSettings,
    title: 'windows.title',
    parent: 'home',
  },
  language: { create: createLanguage, title: 'lang.title', parent: 'windows' },
  pair: { create: createPairGuide, title: 'pair.title', parent: 'home' },
  enhancement: {
    create: createEnhancement,
    title: 'mic.enhancement',
    parent: 'home',
  },
  micModes: { create: createMicModes, title: 'mic.modes', parent: 'windows' },
  mixer: { create: createMixer, title: 'mixer.title', parent: 'windows' },
  hotkeys: { create: createHotkeys, title: 'hotkeys.title', parent: 'windows' },
  legal: { create: createLegal, title: 'legal.title', parent: 'home' },
};

const built = new Map<PageName, Built>();
let requested: PageName = 'home';
let shown: PageName | null = null;
let navDir = 0;
// The pages Back left, most recent last: where Forward (mouse button, Alt+Right) goes. Opening a page empties it.
const forwardPages: PageName[] = [];

const schedule = createFrame(() => {
  render();
});
const ctx: Ctx = {
  go: (page) => {
    forwardPages.length = 0;
    requested = page;
    navDir = 1;
    ctx.update('page');
  },
  update: (...sections) => {
    mark(...sections);
    schedule();
  },
};
const back = (): void => {
  if (!shown) {
    return;
  }
  if (ROUTES[shown].parent) {
    forwardPages.push(shown);
  }
  requested = ROUTES[shown].parent ?? 'home';
  navDir = -1;
  ctx.update('page');
};
const forward = (): void => {
  const page = forwardPages.pop();
  // Only from the page Back went to: the app can have replaced it meanwhile (no devices, restart needed).
  if (!page || ROUTES[page].parent !== shown) {
    forwardPages.length = 0;
    return;
  }
  requested = page;
  navDir = 1;
  ctx.update('page');
};

let titlebar!: HTMLDivElement;
let fitted = 0;
let backBtn!: HTMLButtonElement;
// The page's h1; it takes the focus on a forward navigation, so a screen reader reads the new page first.
let pageTitle!: HTMLHeadingElement;
let appTitle!: HTMLHeadingElement;
let body!: HTMLDivElement;
let announce!: HTMLDivElement;
const toast = createToast((action, id, device) => {
  if (action === 'openSettings') {
    post({ type: 'openBluetoothSettings' });
  } else if (id === 'bluetoothNative') {
    post({ type: 'retryBluetooth' });
  } else if (id === 'updateDownloadFailed' || id === 'updateInstallFailed') {
    post({ type: 'updateNow' });
  } else {
    const id = device ?? store.selected;
    if (id !== null) {
      post({ type: action === 'tryAgain' ? 'connect' : 'reconnect', id });
    }
  }
});
const noDrag = (e: MouseEvent): void => {
  e.stopPropagation();
};
const shell = (
  <div class="n-window">
    <div
      class="n-titlebar"
      ref={titlebar}
      onmousedown={(e) => {
        if (e.button === 0) {
          e.preventDefault();
          post({ type: 'beginDrag' });
        }
      }}
    >
      <button
        type="button"
        class="n-iconbtn n-back"
        l:aria-label="common.back"
        hidden
        ref={backBtn}
        onmousedown={noDrag}
        onclick={back}
      >
        <Icon name="chevron-left" />
      </button>
      <h1 class="n-titlebar__title" tabindex="-1" hidden ref={pageTitle} />
      <h1 class="n-titlebar__app" ref={appTitle}>
        <NearMark />
        <span class="nm-wordmark" l:text="app.name" />
      </h1>
      <div class="n-titlebar__caps">
        <button
          type="button"
          class="n-iconbtn"
          l:aria-label="window.minimize"
          onmousedown={noDrag}
          onclick={() => {
            post({ type: 'minimize' });
          }}
        >
          <Icon name="minimize" />
        </button>
        <button
          type="button"
          class="n-iconbtn n-iconbtn--close"
          l:aria-label="window.close"
          onmousedown={noDrag}
          onclick={() => {
            post({ type: 'close' });
          }}
        >
          <Icon name="close" />
        </button>
      </div>
    </div>
    <div class="n-body" ref={body} />
    {toast.el}
    <div class="n-sr" role="status" ref={announce} />
  </div>
);
document.body.append(shell);
shell.append(createOverlayScroll(body));
const announcer = createAnnouncer(announce);

const pageOf = (name: PageName): Built => {
  let b = built.get(name);
  if (!b) {
    const page = ROUTES[name].create(ctx);
    b = {
      page,
      renders: Object.entries(page.sections) as [Section, () => void][],
    };
    built.set(name, b);
  }

  return b;
};

const renderTitle = (): void => {
  const key = shown ? ROUTES[shown].title : null;
  setHidden(backBtn, !key);
  setHidden(pageTitle, !key);
  setHidden(appTitle, !!key);
  if (key) {
    setText(pageTitle, t(key));
  }
};

const renderPage = (): void => {
  // An adapter Near can't use leaves only its own page, the language page and the legal page.
  const top: PageName =
    requested === 'legal'
      ? 'legal'
      : store.firstRun
        ? 'firstRun'
        : store.restartPending
          ? 'restartNeeded'
          : store.adapterUnsupported
            ? requested === 'language'
              ? 'language'
              : 'unsupported'
            : store.devices.length === 0
              ? 'empty'
              : requested;
  if (
    top === 'firstRun' ||
    top === 'empty' ||
    top === 'unsupported' ||
    top === 'restartNeeded'
  ) {
    requested = 'home';
  }
  if (top === shown) {
    return;
  }
  const left = shown;
  // Not only Back leaves a page: it is also replaced when the app state changes (no devices, restart needed).
  if (left) {
    built.get(left)?.page.leave?.();
  }
  const b = pageOf(top);
  const el = b.page.el;
  el.classList.remove('n-page-enter', 'n-page-back');
  if (left && navDir) {
    el.classList.add(navDir > 0 ? 'n-page-enter' : 'n-page-back');
  }
  body.replaceChildren(el);
  body.scrollTop = 0;
  shown = top;
  renderTitle();
  for (const [section, run] of b.renders) {
    run();
    dirty.delete(section);
  }
  if (navDir > 0 && ROUTES[top].title) {
    pageTitle.focus();
  } else if (navDir < 0 && left) {
    b.page.returnFocus?.(left)?.focus();
  }
  navDir = 0;
};

// The welcome page asks for a window height that shows all of it: titlebar, body padding and its centred box's
// content (the box itself stretches to the window, so its children are measured).
const fitFirstRun = (page: HTMLElement): void => {
  const box = page.firstElementChild as HTMLElement;
  const top = (box.firstElementChild as HTMLElement).getBoundingClientRect()
    .top;
  const bottom = (box.lastElementChild as HTMLElement).getBoundingClientRect()
    .bottom;
  const bodyStyle = getComputedStyle(body);
  const boxStyle = getComputedStyle(box);
  const height = Math.ceil(
    titlebar.offsetHeight +
      parseFloat(bodyStyle.paddingTop) +
      parseFloat(boxStyle.paddingTop) +
      (bottom - top) +
      parseFloat(boxStyle.paddingBottom) +
      parseFloat(bodyStyle.paddingBottom),
  );
  if (height !== fitted) {
    fitted = height;
    post({ type: 'fitHeight', height });
  }
};

const render = (): void => {
  if (store.announce) {
    const text = store.announce;
    store.announce = '';
    announcer(text);
  }
  if (store.toasts.length > 0) {
    for (const { id, code, device } of store.toasts) {
      toast.show(id, code, device);
    }
    shell.insertBefore(toast.el, announce);
    store.toasts.length = 0;
  }
  if (store.relabel) {
    store.relabel = false;
    toast.relabel();
  }
  if (!store.ready) {
    return;
  }
  if (dirty.has('page')) {
    renderPage();
  }
  if (dirty.has('title')) {
    renderTitle();
  }
  if (
    shown &&
    (current() ||
      shown === 'firstRun' ||
      shown === 'empty' ||
      shown === 'unsupported' ||
      shown === 'language')
  ) {
    for (const [section, run] of pageOf(shown).renders) {
      if (dirty.has(section)) {
        run();
      }
    }
  }
  dirty.clear();
  if (shown === 'firstRun') {
    fitFirstRun(pageOf('firstRun').page.el);
  }
};

const onMessage = (msg: HostToMain): void => {
  applyCommon(msg, onMessage);
  apply(msg);
  schedule();
};
listen<HostToMain>(onMessage);

const canGoBack = (): boolean => !!shown && !!ROUTES[shown].parent;
document.addEventListener('keydown', (e) => {
  if (e.key === 'Escape' && canGoBack()) {
    back();
  } else if (e.key === 'BrowserBack' || (e.altKey && e.key === 'ArrowLeft')) {
    e.preventDefault();
    if (canGoBack()) {
      back();
    }
  } else if (
    e.key === 'BrowserForward' ||
    (e.altKey && e.key === 'ArrowRight')
  ) {
    e.preventDefault();
    forward();
  }
});
// The mouse's back and forward buttons (3 and 4).
document.addEventListener('mouseup', (e) => {
  if (e.button === 3) {
    e.preventDefault();
    if (canGoBack()) {
      back();
    }
  } else if (e.button === 4) {
    e.preventDefault();
    forward();
  }
});

post({ type: 'ready', page: 'main' });
