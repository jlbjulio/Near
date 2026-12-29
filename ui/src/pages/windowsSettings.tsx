import { Note } from '../components/common';
import { createSegmented } from '../components/segmented';
import { createSwitchRow, type SwitchRow } from '../components/switchRow';
import {
  isBlocked,
  setBlocked,
  setChecked,
  setDisabled,
  setHidden,
  setText,
} from '../dom';
import { post } from '../host';
import { t } from '../i18n';
import { Icon, Spinner } from '../icons';
import type { Theme } from '../protocol';
import { capsOf, current, live, store, updateText } from '../state';
import { getTheme, getUseAccent, setThemePrefs } from '../theme';
import type { Ctx, Page } from './page';

export const createWindowsSettings = (ctx: Ctx): Page => {
  const hostToggle =
    (name: 'disableHandsFree' | 'lowLatency' | 'lowLatencyMic' | 'hdVoice') =>
    (value: boolean): void => {
      const d = current();
      if (d) {
        d.host[name] = value;
        post({ type: 'setHostSetting', id: d.id, name, value });
        ctx.update('windows');
      }
    };
  let forDevice!: HTMLHeadingElement;
  let langValue!: HTMLSpanElement;
  let toLanguage!: HTMLButtonElement;
  let toMicModes!: HTMLButtonElement;
  let toMixer!: HTMLButtonElement;
  let toHotkeys!: HTMLButtonElement;
  const handsFree = createSwitchRow({
    id: 'hfpTitle',
    title: 'windows.handsFree',
    desc: 'windows.handsFreeDesc',
    onChange: hostToggle('disableHandsFree'),
  });
  // Windows takes a few seconds to apply a change, so a spinner takes the switch's place meanwhile.
  const handsFreeSwitch = handsFree.row.lastElementChild as HTMLElement;
  const handsFreeSpin = (
    <span
      class="n-switch-spin"
      role="img"
      l:aria-label="common.checking"
      hidden
    >
      <Spinner class="n-spinner--sm" />
    </span>
  ) as HTMLSpanElement;
  handsFree.row.append(handsFreeSpin);
  const hdVoice = createSwitchRow({
    id: 'hdVoiceTitle',
    title: 'windows.hdVoice',
    desc: 'windows.hdVoiceDesc',
    onChange: hostToggle('hdVoice'),
  });
  const handsFreeNoteRow = (
    <div class="n-row" hidden>
      {Note({ label: 'windows.handsFreeNoStereoMic', warning: true })}
    </div>
  ) as HTMLDivElement;
  const latency = createSwitchRow({
    id: 'latencyTitle',
    title: 'windows.latency',
    desc: 'windows.latencyDesc',
    stack: true,
    onChange: hostToggle('lowLatency'),
  });
  const latencyNote = Note({ label: 'windows.latencyNote', warning: true });
  latencyNote.hidden = true;
  latency.row.append(latencyNote);
  const latencyMic = createSwitchRow({
    id: 'latencyMicTitle',
    title: 'windows.latencyMic',
    desc: 'windows.latencyMicDesc',
    stack: true,
    onChange: hostToggle('lowLatencyMic'),
  });
  const latencyMicNote = Note({
    label: 'windows.latencyMicNote',
    warning: true,
  });
  latencyMicNote.hidden = true;
  const latencyMicHdNote = Note({
    label: 'windows.latencyMicHdNote',
    warning: true,
  });
  latencyMicHdNote.hidden = true;
  latencyMic.row.append(latencyMicNote, latencyMicHdNote);
  const startup = createSwitchRow({
    id: 'startupTitle',
    title: 'windows.startup',
    desc: 'windows.startupDesc',
    onChange: (value) => {
      store.startup = value;
      post({ type: 'setStartup', value });
    },
  });
  const accent = createSwitchRow({
    id: 'accentTitle',
    title: 'windows.accent',
    desc: 'windows.accentDesc',
    onChange: (value) => {
      setThemePrefs({ useAccent: value });
      post({ type: 'setAccent', value });
    },
  });
  const speakerSwitch = createSwitchRow({
    id: 'speakerSwitchTitle',
    title: 'windows.speakerSwitch',
    desc: 'windows.speakerSwitchDesc',
    onChange: (value) => {
      store.speakerSwitch = value;
      post({ type: 'setSpeakerSwitch', value });
      setHidden(speakerResume.row, !value);
    },
  });
  const speakerResume = createSwitchRow({
    id: 'speakerResumeTitle',
    title: 'windows.speakerResume',
    desc: 'windows.speakerResumeDesc',
    onChange: (value) => {
      store.speakerResume = value;
      post({ type: 'setSpeakerResume', value });
    },
  });
  const casePopup = createSwitchRow({
    id: 'casePopupTitle',
    title: 'windows.casePopup',
    desc: 'windows.casePopupDesc',
    onChange: (value) => {
      store.casePopup = value;
      post({ type: 'setCasePopup', value });
    },
  });
  const lowBatteryAlert = createSwitchRow({
    id: 'lowBatteryAlertTitle',
    title: 'windows.lowBatteryAlert',
    desc: 'windows.lowBatteryAlertDesc',
    onChange: (value) => {
      store.lowBatteryAlert = value;
      post({ type: 'setLowBatteryAlert', value });
    },
  });
  let versionText!: HTMLSpanElement;
  let updateStatus!: HTMLSpanElement;
  let updateBtn!: HTMLButtonElement;
  const theme = createSegmented<Theme>({
    name: 'theme',
    legend: 'windows.theme',
    items: [
      { value: 'light', label: 'windows.themeLight' },
      { value: 'dark', label: 'windows.themeDark' },
      { value: 'auto', label: 'windows.themeAuto' },
    ],
    onChange: (value) => {
      setThemePrefs({ theme: value });
      post({ type: 'setTheme', theme: value });
    },
  });

  const el = (
    <div class="n-page">
      <section class="n-group">
        <h2 class="n-group__title" ref={forDevice} />
        <div class="n-list">
          {handsFree.row}
          {handsFreeNoteRow}
          {latency.row}
          {latencyMic.row}
          {hdVoice.row}
        </div>
      </section>
      <section class="n-group">
        <h2 class="n-group__title" l:text="app.name" />
        <div class="n-list">
          <button
            type="button"
            class="n-row n-row--nav"
            ref={toMicModes}
            onclick={() => {
              ctx.go('micModes');
            }}
          >
            <span class="n-row__text">
              <span class="n-row__title" l:text="mic.modes" />
              <span class="n-row__desc" l:text="mic.modesDesc" />
            </span>
            <span class="n-row__end">
              <Icon name="chevron-right" />
            </span>
          </button>
          <button
            type="button"
            class="n-row n-row--nav"
            ref={toMixer}
            onclick={() => {
              ctx.go('mixer');
            }}
          >
            <span class="n-row__text">
              <span class="n-row__title" l:text="mixer.title" />
              <span class="n-row__desc" l:text="mixer.desc" />
            </span>
            <span class="n-row__end">
              <Icon name="chevron-right" />
            </span>
          </button>
          <button
            type="button"
            class="n-row n-row--nav"
            ref={toHotkeys}
            onclick={() => {
              ctx.go('hotkeys');
            }}
          >
            <span class="n-row__text">
              <span class="n-row__title" l:text="hotkeys.title" />
              <span class="n-row__desc" l:text="hotkeys.desc" />
            </span>
            <span class="n-row__end">
              <Icon name="chevron-right" />
            </span>
          </button>
          {startup.row}
          {speakerSwitch.row}
          {speakerResume.row}
          {casePopup.row}
          {lowBatteryAlert.row}
          <div class="n-row n-row--stack">
            <div class="n-row__head">
              <div class="n-row__text">
                <span class="n-row__title" l:text="windows.theme" />
                <span class="n-row__desc" l:text="windows.themeDesc" />
              </div>
            </div>
            {theme.el}
          </div>
          <button
            type="button"
            class="n-row n-row--nav"
            ref={toLanguage}
            onclick={() => {
              ctx.go('language');
            }}
          >
            <span class="n-row__text">
              <span class="n-row__title" l:text="lang.title" />
            </span>
            <span class="n-row__end">
              <span class="n-row__value" ref={langValue} />
              <Icon name="chevron-right" />
            </span>
          </button>
          {accent.row}
        </div>
      </section>
      <section class="n-group">
        <h2 class="n-group__title" l:text="update.title" />
        <div class="n-list">
          <div class="n-row">
            <div class="n-row__text">
              <span class="n-row__title" ref={versionText} />
              <span class="n-row__desc" role="status" ref={updateStatus} />
            </div>
            <span class="n-row__end">
              <button
                type="button"
                class="n-btn n-btn--secondary"
                ref={updateBtn}
                onclick={() => {
                  if (isBlocked(updateBtn)) {
                    return;
                  }
                  const u = store.update;
                  post({
                    type:
                      u.status === 'downloading'
                        ? 'cancelUpdate'
                        : u.available
                          ? 'updateNow'
                          : 'checkUpdate',
                  });
                }}
              />
            </span>
          </div>
        </div>
      </section>
    </div>
  ) as HTMLDivElement;

  const renderHost = (row: SwitchRow, on: boolean, locked: boolean): void => {
    setChecked(row.input, on);
    setDisabled(row.input, locked);
  };
  const render = (): void => {
    const d = current();
    if (!d) {
      return;
    }
    const locked = !live(d);
    setText(forDevice, t('windows.forDevice', { name: d.name }));
    const caps = capsOf(d);
    const hdVoiceOffered = caps.has('hdVoice');
    // HD voice keeps Windows' Hands-Free off.
    const hdVoiceOn = hdVoiceOffered && d.host.hdVoice;
    const applying = store.handsFreeApplying.has(d.id);
    renderHost(
      handsFree,
      hdVoiceOn || d.host.disableHandsFree,
      locked || hdVoiceOn,
    );
    setHidden(handsFreeSwitch, applying);
    setHidden(handsFreeSpin, !applying);
    setHidden(hdVoice.row, !hdVoiceOffered);
    renderHost(hdVoice, d.host.hdVoice, locked || applying);
    // Only while Hands-Free mode is off and nothing else carries the mic.
    setHidden(
      handsFreeNoteRow,
      !caps.has('noStereoMic') || hdVoiceOn || !d.host.disableHandsFree,
    );
    renderHost(latency, d.host.lowLatency, locked);
    setHidden(latencyNote, !d.host.lowLatency);
    // Only for a pair whose mic comes through Near.
    setHidden(latencyMic.row, caps.has('noStereoMic') && !hdVoiceOn);
    renderHost(latencyMic, d.host.lowLatencyMic, locked);
    setHidden(latencyMicNote, !d.host.lowLatencyMic || hdVoiceOn);
    setHidden(latencyMicHdNote, !d.host.lowLatencyMic || !hdVoiceOn);
    setChecked(startup.input, store.startup);
    setChecked(speakerSwitch.input, store.speakerSwitch);
    setChecked(speakerResume.input, store.speakerResume);
    setHidden(speakerResume.row, !store.speakerSwitch);
    setChecked(casePopup.input, store.casePopup);
    setChecked(lowBatteryAlert.input, store.lowBatteryAlert);
    theme.set(getTheme());
    setChecked(accent.input, getUseAccent());
    const lang = store.languageByCode.get(store.language);
    setText(langValue, lang ? lang.originalName : t('lang.sameAsWindows'));
  };

  const renderUpdate = (): void => {
    const u = store.update;
    const busy = u.status === 'checking';
    setText(versionText, t('update.version', { version: u.version }));
    setText(updateStatus, updateText());
    setText(
      updateBtn,
      t(
        u.status === 'downloading'
          ? 'update.cancel'
          : u.available
            ? 'update.now'
            : 'update.check',
      ),
    );
    setBlocked(updateBtn, busy);
  };

  return {
    el,
    sections: { windows: render, update: renderUpdate },
    returnFocus: (from) =>
      from === 'language'
        ? toLanguage
        : from === 'micModes'
          ? toMicModes
          : from === 'mixer'
            ? toMixer
            : from === 'hotkeys'
              ? toHotkeys
              : null,
  };
};
