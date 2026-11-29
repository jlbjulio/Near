import { Choice, createChoiceList } from '../components/choiceList';
import { Note } from '../components/common';
import { WeightMeter } from '../components/weightMeter';
import { isBlocked, setBlocked, setClass, setText } from '../dom';
import { post } from '../host';
import { bindText, labelsVersion, t } from '../i18n';
import type { MicMode, MicOption } from '../protocol';
import { applyMicConfig, current, effectiveMode, live, store } from '../state';
import { createCheck, createLoading, type Mark } from './enhancement';
import type { Ctx, Page } from './page';

type Hint = { el: HTMLSpanElement; option: MicOption };
type ModelGroup = { rows: Map<string, HTMLButtonElement>; check: Mark };

const MODES: MicMode[] = ['standard', 'voiceIsolation', 'wideSpectrum'];
const MODE_MIN = 1;
const RAW = 'raw';
// MMAC/s from which the hint shows GMAC/s.
const GMAC = 1000;

export const createMicModes = (ctx: Ctx): Page => {
  const modes = createChoiceList<MicMode>({
    items: [
      { value: 'standard', label: 'mic.standard' },
      { value: 'voiceIsolation', label: 'mic.voiceIsolation' },
      { value: 'wideSpectrum', label: 'mic.wideSpectrum' },
    ],
    onPick: (mode) => {
      const enabled = store.micEnabled;
      const on = !enabled.has(mode);
      if (!on && enabled.size <= MODE_MIN) {
        return;
      }
      const next: MicMode[] = [];
      for (const m of MODES) {
        if (m === mode ? on : enabled.has(m)) {
          next.push(m);
        }
      }
      applyMicConfig({ ...store.micConfig, modes: next });
      post({ type: 'setMicModes', modes: next });
      ctx.update('mic');
    },
  });

  const groups = {} as Record<MicMode, ModelGroup>;
  const hints: Hint[] = [];
  const load = createLoading();
  let hintsVersion = -1;
  let hintsTimes = '';

  let modeList!: HTMLDivElement;
  let testDesc!: HTMLSpanElement;
  let testBtn!: HTMLButtonElement;
  const el = (
    <div class="n-page">
      {Note({ label: 'mic.note' })}
      <section class="n-group">
        <h2 class="n-group__title" l:text="mic.testTitle" />
        <div class="n-list">
          <div class="n-row">
            <div class="n-row__text">
              <span class="n-row__title" l:text="mic.test" />
              <span class="n-row__desc" role="status" ref={testDesc} />
            </div>
            <span class="n-row__end">
              <button
                type="button"
                class="n-btn n-btn--secondary"
                l:text="mic.testStart"
                ref={testBtn}
                onclick={() => {
                  if (isBlocked(testBtn)) {
                    return;
                  }
                  store.micTest = 'recording';
                  post({ type: 'micTest' });
                  ctx.update('mic');
                }}
              />
            </span>
          </div>
        </div>
      </section>
      <section class="n-group">
        <h2
          class="n-group__title"
          id="micModesTitle"
          l:text="mic.modesGroup"
        />
        <div
          class="n-list"
          role="group"
          aria-labelledby="micModesTitle"
          ref={modeList}
        />
        <p class="n-group__foot" l:text="mic.modesGroupDesc" />
      </section>
    </div>
  ) as HTMLDivElement;
  modeList.append(...modes.rows);

  for (const mode of MODES) {
    const titleId = `${mode}ModelsTitle`;
    let list!: HTMLDivElement;
    el.append(
      <section class="n-group">
        <h2 class="n-group__title" id={titleId} l:text={`mic.${mode}`} />
        <div
          class="n-list"
          role="radiogroup"
          aria-labelledby={titleId}
          ref={list}
        />
      </section>,
    );
    const rows = new Map<string, HTMLButtonElement>();
    for (const option of store.micCatalog[mode]) {
      const pick = (): void => {
        store.micConfig.models[mode] = option.id;
        post({ type: 'setMicModel', mode, name: option.id });
        ctx.update('mic');
      };
      let row: HTMLButtonElement;
      if (option.id === RAW) {
        row = Choice(
          'radio',
          bindText('mic.raw'),
          pick,
          (
            <span class="n-row__desc">{bindText('mic.rawDesc')}</span>
          ) as HTMLSpanElement,
        );
      } else {
        const hint = (<span />) as HTMLSpanElement;
        hints.push({ el: hint, option });
        row = Choice(
          'radio',
          option.name,
          pick,
          (
            <span class="n-row__desc n-weight">
              {WeightMeter(option.weight)}
              {hint}
            </span>
          ) as HTMLSpanElement,
        );
      }
      rows.set(option.id, row);
      list.append(row);
    }
    groups[mode] = { rows, check: createCheck(list) };
  }

  const renderHints = (): void => {
    const format = new Intl.NumberFormat(document.documentElement.lang, {
      maximumFractionDigits: 1,
    });
    for (const { el: hint, option } of hints) {
      const delay = format.format(option.latencyMs);
      const threads = option.threads;
      const mmacs = option.mmacs;
      let compute: string;
      if (mmacs === 0) {
        compute = t('mic.computeDsp');
      } else if (mmacs >= GMAC) {
        compute = `${format.format(mmacs / GMAC)} GMAC/s`;
      } else {
        compute = `${format.format(mmacs)} MMAC/s`;
      }
      const usage =
        threads > 1
          ? t('mic.usageThreads', { threads, compute, delay })
          : t('mic.usage', { compute, delay });
      // Measured on this PC once the model ran; over the budget it can't keep up and Near steps down.
      const took = store.frameMs[option.id];
      let measured = '';
      if (took !== undefined) {
        const ms = format.format(took);
        measured = ` · ${t(took > store.frameBudgetMs ? 'mic.measuredSlow' : 'mic.measured', { ms })}`;
      }
      setText(hint, usage + measured);
    }
  };

  const TEST_TEXT = {
    recording: 'mic.testRecording',
    playing: 'mic.testPlaying',
    done: 'mic.testDesc',
    noMic: 'mic.testNoMic',
    failed: 'mic.testFailed',
  } as const;

  const renderTest = (): void => {
    const phase = store.micTest;
    const busy = phase === 'recording' || phase === 'playing';
    setText(testDesc, t(phase ? TEST_TEXT[phase] : 'mic.testDesc'));
    setBlocked(testBtn, busy);
    setClass(testBtn, 'is-loading', busy);
  };

  const render = (): void => {
    const times = JSON.stringify(store.frameMs);
    if (hintsVersion !== labelsVersion || hintsTimes !== times) {
      hintsVersion = labelsVersion;
      hintsTimes = times;
      renderHints();
    }
    renderTest();
    const models = store.micConfig.models;
    for (const mode of MODES) {
      modes.set(mode, store.micEnabled.has(mode));
      const group = groups[mode];
      group.check(group.rows.get(models[mode]) ?? null);
    }
    const d = current();
    const loadingId = store.micLoading.mode;
    load(
      d && live(d) && loadingId !== null
        ? (groups[effectiveMode(d.host.micMode)].rows.get(loadingId) ?? null)
        : null,
    );
  };

  return { el, sections: { mic: render } };
};
