// First-run page; "Agree and get started" accepts the not-an-Apple-app terms.
import { createSwitch } from '../components/common';
import { setChecked, setText } from '../dom';
import { post } from '../host';
import { t, type LabelKey } from '../i18n';
import { Icon, type IconName } from '../icons';
import { current, micLabel, store } from '../state';
import type { Ctx, Page } from './page';

// The Near mic's name parts: the connected pair, else the selected one.
const micVars = (): { name: string; label: string } => {
  const d =
    store.attached === null
      ? current()
      : (store.byId.get(store.attached) ?? current());

  return { name: d?.name ?? 'AirPods', label: micLabel(d) };
};

const Fact = (p: { icon: IconName; title: LabelKey; desc: LabelKey }) => (
  <li>
    <span class="n-steps__icon">
      <Icon name={p.icon} />
    </span>
    <span>
      <span class="n-steps__title" l:text={p.title} />
      <span class="n-steps__desc" l:text={p.desc} />
    </span>
  </li>
);

export const createFirstRun = (ctx: Ctx): Page => {
  const startup = createSwitch('frStartupTitle', (value) => {
    store.startup = value;
    post({ type: 'setStartup', value });
  });
  let readTerms!: HTMLButtonElement;
  let micDesc!: HTMLSpanElement;
  const el = (
    <div class="n-page">
      <div class="n-empty">
        <h1
          class="n-empty__title n-empty__title--display"
          l:text="firstRun.title"
        />
        <p class="n-empty__body" l:text="firstRun.body" />
        <ul class="n-steps">
          <Fact icon="pc" title="firstRun.trayTitle" desc="firstRun.trayDesc" />
          <li>
            <span class="n-steps__icon">
              <Icon name="mic" />
            </span>
            <span>
              <span class="n-steps__title" l:text="firstRun.micTitle" />
              <span class="n-steps__desc" ref={micDesc} />
            </span>
          </li>
          <li>
            <span class="n-steps__icon">
              <Icon name="power" />
            </span>
            <span class="n-steps__row">
              <span class="n-steps__grow">
                <span
                  class="n-steps__title"
                  id="frStartupTitle"
                  l:text="windows.startup"
                />
                <span class="n-steps__desc" l:text="firstRun.startupDesc" />
              </span>
              {startup.el}
            </span>
          </li>
        </ul>
        <section class="n-disclaimer" aria-labelledby="frLegalTitle">
          <h2
            class="n-steps__title"
            id="frLegalTitle"
            l:text="legal.firstRunTitle"
          />
          <p class="n-empty__body" l:text="legal.firstRunBody" />
          <button
            type="button"
            class="n-btn n-btn--subtle"
            l:text="legal.readTerms"
            ref={readTerms}
            onclick={() => {
              ctx.go('legal');
            }}
          />
        </section>
        <div class="n-empty__actions">
          <button
            type="button"
            class="n-btn n-btn--primary n-btn--lg n-btn--block"
            l:text="firstRun.agree"
            onclick={() => {
              store.firstRun = false;
              post({ type: 'getStarted' });
              ctx.update('page');
            }}
          />
        </div>
      </div>
    </div>
  ) as HTMLDivElement;

  return {
    el,
    sections: {
      firstRun: () => {
        setChecked(startup.input, store.startup);
      },
      mic: () => {
        setText(micDesc, t('firstRun.micDesc', micVars()));
      },
    },
    returnFocus: () => readTerms,
  };
};
