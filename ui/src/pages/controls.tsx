// Controls page; each group shows only when the AirPods support it.
import { createChoiceList } from '../components/choiceList';
import { type Busy, createBusy } from '../components/common';
import { createSegmented, type Segmented } from '../components/segmented';
import { setDisabled, setHidden, setText } from '../dom';
import { post } from '../host';
import { labelsVersion, t, type LabelKey } from '../i18n';
import { Icon, type IconName } from '../icons';
import type { HoldDuration, PressSpeed, StemMode } from '../protocol';
import { capsOf, current, live, store } from '../state';
import type { Ctx, Page } from './page';

type SegRow<V extends string> = {
  row: HTMLDivElement;
  busy: Busy;
  seg: Segmented<V>;
};

const STEM_ORDER: StemMode[] = [
  'off',
  'noiseCancellation',
  'transparency',
  'adaptive',
];
const STEM_MIN = 2;
const DUCK_MIN = 10;
const DUCK_MAX = 90;
const TONE_MIN = 15;
const TONE_MAX = 100;

const segRow = <V extends string>(
  icon: IconName,
  title: LabelKey,
  desc: LabelKey,
  seg: Segmented<V>,
): SegRow<V> => {
  const busy = createBusy(seg.el, seg.el.elements);
  const row = (
    <div class="n-row n-row--stack">
      <div class="n-row__head">
        <span class="n-row__lead">
          <Icon name={icon} />
        </span>
        <div class="n-row__text">
          <span class="n-row__title" l:text={title} />
          <span class="n-row__desc" l:text={desc} />
        </div>
        {busy.spin}
      </div>
      {seg.el}
    </div>
  ) as HTMLDivElement;

  return { row, busy, seg };
};

export const createControls = (ctx: Ctx): Page => {
  const press = segRow(
    'double',
    'controls.pressSpeed',
    'controls.pressSpeedDesc',
    createSegmented<PressSpeed>({
      name: 'pressSpeed',
      legend: 'controls.pressSpeed',
      items: [
        { value: 'default', label: 'controls.default' },
        { value: 'slower', label: 'controls.slower' },
        { value: 'slowest', label: 'controls.slowest' },
      ],
      onChange: (value) => {
        if (store.state) {
          store.state.pressSpeed = value;
        }
        post({ type: 'setPressSpeed', value });
      },
    }),
  );
  const hold = segRow(
    'hold',
    'controls.holdDuration',
    'controls.holdDurationDesc',
    createSegmented<HoldDuration>({
      name: 'holdDuration',
      legend: 'controls.holdDuration',
      items: [
        { value: 'default', label: 'controls.default' },
        { value: 'shorter', label: 'controls.shorter' },
        { value: 'shortest', label: 'controls.shortest' },
      ],
      onChange: (value) => {
        if (store.state) {
          store.state.holdDuration = value;
        }
        post({ type: 'setHoldDuration', value });
      },
    }),
  );
  /* Press-and-hold cycle. The Off row shows only while Allow Off isn't known to be off; a click that would leave fewer
     than STEM_MIN modes is silently ignored, as on iPhone. */
  const stemChecked = new Set<StemMode>();
  const stem = createChoiceList<StemMode>({
    items: [
      { value: 'off', label: 'nc.off' },
      { value: 'transparency', label: 'nc.transparency' },
      { value: 'adaptive', label: 'nc.adaptive' },
      { value: 'noiseCancellation', label: 'nc.noiseCancellation' },
    ],
    onPick: (mode) => {
      const d = current();
      const on = !stemChecked.has(mode);
      if (!d || (!on && stemChecked.size <= STEM_MIN)) {
        return;
      }
      const modes: StemMode[] = [];
      for (const m of STEM_ORDER) {
        if (m === mode ? on : stemChecked.has(m)) {
          modes.push(m);
        }
      }
      d.stemModes = modes;
      post({ type: 'setStemModes', id: d.id, modes });
      ctx.update('controls');
    },
  });

  let stemGroup!: HTMLElement;
  let stemList!: HTMLDivElement;
  // Conversation awareness "Lower media to"; enabled while the pair is attached, even with the feature off.
  let duckGroup!: HTMLElement;
  let duck!: HTMLInputElement;
  let duckValue!: HTMLSpanElement;
  let lastDuck: number | null = null;
  let duckVersion = -1;
  const showDuck = (value: number): void => {
    duck.style.setProperty(
      '--v',
      `${((value - DUCK_MIN) * 100) / (DUCK_MAX - DUCK_MIN)}%`,
    );
    setText(duckValue, t('battery.pct', { pct: value }));
  };
  let pressGroup!: HTMLElement;
  let toneGroup!: HTMLElement;
  let toneHead!: HTMLDivElement;
  let tone!: HTMLInputElement;
  let toneValue!: HTMLSpanElement;
  let lastTone: number | null = null;
  let adaptiveGroup!: HTMLElement;
  let adaptiveHead!: HTMLDivElement;
  let adaptiveSlider!: HTMLInputElement;
  let lastAdaptive: number | null = null;
  const showAdaptive = (value: string): void => {
    adaptiveSlider.style.setProperty('--v', `${value}%`);
  };

  const showTone = (value: string): void => {
    tone.style.setProperty(
      '--v',
      `${((Number(value) - TONE_MIN) * 100) / (TONE_MAX - TONE_MIN)}%`,
    );
    setText(toneValue, value);
  };

  const el = (
    <div class="n-page">
      <section class="n-group" ref={pressGroup}>
        <h2 class="n-group__title" l:text="controls.pressTitle" />
        <div class="n-list">
          {press.row}
          {hold.row}
        </div>
      </section>
      <section class="n-group" ref={stemGroup}>
        <h2 class="n-group__title" id="stemTitle" l:text="stem.title" />
        <div
          class="n-list"
          role="group"
          aria-labelledby="stemTitle"
          ref={stemList}
        />
      </section>
      <section class="n-group" ref={duckGroup}>
        <h2 class="n-group__title" l:text="features.conversation" />
        <div class="n-list">
          <div class="n-row n-row--stack">
            <div class="n-row__head">
              <div class="n-row__text">
                <span
                  class="n-row__title"
                  id="duckTitle"
                  l:text="features.duck"
                />
                <span class="n-row__desc" l:text="features.duckDesc" />
              </div>
            </div>
            <div class="n-slider">
              <input
                class="n-slider__input"
                type="range"
                min={String(DUCK_MIN)}
                max={String(DUCK_MAX)}
                step="5"
                aria-labelledby="duckTitle"
                ref={duck}
                oninput={() => {
                  showDuck(Number(duck.value));
                }}
                onchange={() => {
                  const d = current();
                  const value = Number(duck.value);
                  lastDuck = value;
                  if (d) {
                    d.host.duckPercent = value;
                    post({
                      type: 'setHostSetting',
                      id: d.id,
                      name: 'duckPercent',
                      value,
                    });
                  }
                }}
              />
              <span class="n-slider__value" ref={duckValue} />
            </div>
          </div>
        </div>
      </section>
      <section class="n-group" ref={adaptiveGroup}>
        <h2 class="n-group__title" l:text="nc.adaptive" />
        <div class="n-list">
          <div class="n-row n-row--stack">
            <div class="n-row__head" ref={adaptiveHead}>
              <div class="n-row__text">
                <span
                  class="n-row__title"
                  id="adaptiveTitle"
                  l:text="controls.adaptiveStrength"
                />
                <span
                  class="n-row__desc"
                  l:text="controls.adaptiveStrengthDesc"
                />
              </div>
            </div>
            <div class="n-slider">
              <span class="n-slider__end" l:text="controls.adaptiveLess" />
              <input
                class="n-slider__input"
                type="range"
                min="0"
                max="100"
                aria-labelledby="adaptiveTitle"
                ref={adaptiveSlider}
                oninput={() => {
                  showAdaptive(adaptiveSlider.value);
                }}
                onchange={() => {
                  const value = Number(adaptiveSlider.value);
                  lastAdaptive = value;
                  if (store.state) {
                    store.state.adaptiveStrength = value;
                  }
                  post({ type: 'setAdaptiveStrength', value });
                }}
              />
              <span class="n-slider__end" l:text="controls.adaptiveMore" />
            </div>
          </div>
        </div>
      </section>
      <section class="n-group" ref={toneGroup}>
        <h2 class="n-group__title" l:text="controls.soundsTitle" />
        <div class="n-list">
          <div class="n-row n-row--stack">
            <div class="n-row__head" ref={toneHead}>
              <div class="n-row__text">
                <span class="n-row__title" l:text="controls.tone" />
                <span class="n-row__desc" l:text="controls.toneDesc" />
              </div>
            </div>
            <div class="n-slider">
              <Icon name="tone" class="n-slider__icon" />
              <input
                class="n-slider__input"
                type="range"
                min={String(TONE_MIN)}
                max={String(TONE_MAX)}
                l:aria-label="controls.tone"
                ref={tone}
                oninput={() => {
                  showTone(tone.value);
                }}
                onchange={() => {
                  const value = Number(tone.value);
                  lastTone = value;
                  if (store.state) {
                    store.state.toneVolume = value;
                  }
                  post({ type: 'setToneVolume', value });
                }}
              />
              <span class="n-slider__value" ref={toneValue} />
            </div>
          </div>
        </div>
      </section>
    </div>
  ) as HTMLDivElement;

  stemList.append(...stem.rows);
  const toneBusy = createBusy(tone, [tone]);
  toneHead.append(toneBusy.spin);
  const adaptiveBusy = createBusy(adaptiveSlider, [adaptiveSlider]);
  adaptiveHead.append(adaptiveBusy.spin);

  const renderStem = (
    modes: StemMode[],
    shown: boolean,
    off: boolean,
    adaptive: boolean,
    locked: boolean,
  ): void => {
    setHidden(stemGroup, !shown);
    if (!shown) {
      return;
    }
    stem.show('off', off);
    stem.show('adaptive', adaptive);
    stemChecked.clear();
    for (const m of modes) {
      stemChecked.add(m);
    }
    stem.lock(locked);
    for (const m of STEM_ORDER) {
      stem.set(m, stemChecked.has(m));
    }
  };

  const renderSeg = <V extends string>(
    r: SegRow<V>,
    shown: boolean,
    locked: boolean,
    checking: boolean,
    notReady: boolean,
    value: V | null,
  ): void => {
    setHidden(r.row, !shown);
    r.busy.set(checking, notReady);
    r.seg.lock(locked);
    r.seg.set(value);
  };

  const render = (): void => {
    const d = current();
    if (!d) {
      return;
    }
    const caps = capsOf(d);
    const st = live(d);
    const pending = !!st && st.checking;
    const notReady = !!st && !st.ready;
    const hasPress = caps.has('pressSpeed');
    const hasHold = caps.has('holdDuration');
    setHidden(pressGroup, !hasPress && !hasHold);
    renderSeg(
      press,
      hasPress,
      !st,
      pending,
      notReady,
      st ? st.pressSpeed : d.saved.pressSpeed,
    );
    renderSeg(
      hold,
      hasHold,
      !st,
      pending,
      notReady,
      st ? st.holdDuration : d.saved.holdDuration,
    );

    renderStem(
      d.stemModes,
      caps.has('listeningMode'),
      !(
        caps.has('allowOff') && (st ? st.allowOff : d.saved.allowOff) === false
      ),
      caps.has('adaptive'),
      !st,
    );

    setHidden(duckGroup, !caps.has('conversationAwareness'));
    setDisabled(duck, !st);
    if (d.host.duckPercent !== lastDuck || duckVersion !== labelsVersion) {
      lastDuck = d.host.duckPercent;
      duckVersion = labelsVersion;
      duck.value = String(lastDuck);
      showDuck(lastDuck);
    }

    // Shown once the pair reports a strength (0x2E), not just Adaptive, so the slider never starts at a guess.
    const strength = st ? st.adaptiveStrength : d.saved.adaptiveStrength;
    setHidden(adaptiveGroup, !caps.has('adaptive') || strength === null);
    adaptiveBusy.set(pending, notReady);
    setDisabled(adaptiveSlider, !st);
    if (strength !== null && strength !== lastAdaptive) {
      lastAdaptive = strength;
      adaptiveSlider.value = String(strength);
      showAdaptive(adaptiveSlider.value);
    }

    setHidden(toneGroup, !caps.has('toneVolume'));
    const value = st ? st.toneVolume : d.saved.toneVolume;
    toneBusy.set(pending, notReady);
    setDisabled(tone, !st);
    if (value !== null && value !== lastTone) {
      lastTone = value;
      tone.value = String(value);
      showTone(tone.value);
    }
    setHidden(toneValue, value === null);
  };

  return { el, sections: { controls: render } };
};
