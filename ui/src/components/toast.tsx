/* One toast at a time; one without an action closes itself after --dur-toast unless hovered or focused, one with an
   action stays until dismissed. A newer toast takes the place of the one showing, which comes back once the newer one
   closes (the notices raised while the window was hidden arrive together). Only its buttons take the pointer
   (app.css), so it never blocks the controls under it. */
import { setHidden, setText } from '../dom';
import { t } from '../i18n';
import { Icon } from '../icons';
import type { DeviceId, ToastId } from '../protocol';

type ToastAction = 'reconnect' | 'tryAgain' | 'openSettings';
type Toast = {
  el: HTMLDivElement;
  show: (id: ToastId, code: string | null, device: DeviceId | null) => void;
  relabel: () => void;
};
type Entry = { id: ToastId; code: string | null; device: DeviceId | null };

// Older waiting toasts drop off.
const WAITING_MAX = 5;

const ACTIONS: Record<ToastId, ToastAction | null> = {
  noResponse: 'reconnect',
  connectFailed: 'tryAgain',
  bluetoothOff: 'openSettings',
  micFailed: null,
  lowLatencyFailed: null,
  handsFreeFailed: null,
  disconnectFailed: null,
  micModelFailed: null,
  micModeStopped: null,
  settingsReset: null,
  serviceDown: null,
  restartToFinish: null,
  bluetoothNative: 'tryAgain',
  updateCheckFailed: null,
  updateDownloadFailed: 'tryAgain',
  updateNotGenuine: null,
  updateInstallFailed: 'tryAgain',
};

const same = (a: Entry, b: Entry): boolean =>
  a.id === b.id && a.device === b.device;

export const createToast = (
  onAction: (action: ToastAction, id: ToastId, device: DeviceId | null) => void,
): Toast => {
  let msg!: HTMLSpanElement;
  let actionBtn!: HTMLButtonElement;
  let shown: Entry | null = null;
  // Toasts a newer one replaced, the latest last.
  const waiting: Entry[] = [];
  let timer = 0;
  let ms = 0;
  const present = (entry: Entry): void => {
    if (!ms) {
      ms =
        parseFloat(getComputedStyle(el).getPropertyValue('--dur-toast')) ||
        4000;
    }
    shown = entry;
    relabel();
    setHidden(el, false);
    arm();
  };
  const hide = (): void => {
    clearTimeout(timer);
    shown = null;
    setHidden(el, true);
    const next = waiting.pop();
    if (next) {
      // Hidden for a frame first, so the alert role announces it as a new one.
      requestAnimationFrame(() => {
        if (!shown) {
          present(next);
        }
      });
    }
  };
  const pause = (): void => {
    clearTimeout(timer);
  };
  const arm = (): void => {
    clearTimeout(timer);
    // One with an action stays until dismissed, so keyboard and screen-reader users can reach its button.
    if (shown && !ACTIONS[shown.id]) {
      timer = setTimeout(hide, ms);
    }
  };
  const el = (
    <div
      class="n-toast"
      role="alert"
      hidden
      onpointerenter={pause}
      onpointerleave={arm}
      onfocusin={pause}
      onfocusout={arm}
      onkeydown={(e) => {
        if (e.key === 'Escape') {
          e.stopPropagation();
          hide();
        }
      }}
    >
      <span class="n-badge n-badge--danger">
        <Icon name="warning" />
      </span>
      <span class="n-toast__msg" ref={msg} />
      <button
        type="button"
        class="n-btn n-btn--subtle"
        ref={actionBtn}
        onclick={() => {
          const entry = shown;
          const action = entry && ACTIONS[entry.id];
          hide();
          if (entry && action) {
            onAction(action, entry.id, entry.device);
          }
        }}
      />
      <button
        type="button"
        class="n-iconbtn"
        l:aria-label="common.dismiss"
        onclick={hide}
      >
        <Icon name="close" />
      </button>
    </div>
  ) as HTMLDivElement;

  const relabel = (): void => {
    if (!shown) {
      return;
    }
    const { id, code } = shown;
    const action = ACTIONS[id];
    setText(msg, t(`toast.${id}`, code === null ? undefined : { code }));
    setHidden(actionBtn, !action);
    if (action) {
      setText(actionBtn, t(`toast.action.${action}`));
    }
  };

  return {
    el,
    show: (id, code, device) => {
      const entry = { id, code, device };
      for (let i = waiting.length - 1; i >= 0; i--) {
        if (same(waiting[i], entry)) {
          waiting.splice(i, 1);
        }
      }
      if (shown && !same(shown, entry)) {
        waiting.push(shown);
        if (waiting.length > WAITING_MAX) {
          waiting.shift();
        }
      }
      present(entry);
    },
    relabel,
  };
};
