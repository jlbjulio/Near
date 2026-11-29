/* Voice enhancement page (app-wide, never locked); the row whose stage is loading shows a spinner in its check slot.
   Also exports the radio-row pieces shared with the Mic modes page. */
import { Choice } from '../components/choiceList';
import { setAttr, setClass } from '../dom';
import { post } from '../host';
import { bindText, t, type LabelKey } from '../i18n';
import { Spinner } from '../icons';
import { store } from '../state';
import type { Ctx, Page } from './page';

export type Mark = (row: HTMLButtonElement | null) => void;

const enhancementKey = (id: string): LabelKey => `mic.enh.${id}` as LabelKey;
export const enhancementName = (id: string | null): string =>
  t(id === null ? 'mic.off' : enhancementKey(id));

const shownRadios = (group: HTMLElement): HTMLButtonElement[] =>
  [...group.children].filter(
    (row): row is HTMLButtonElement =>
      row instanceof HTMLButtonElement &&
      row.getAttribute('role') === 'radio' &&
      !row.hidden,
  );

/* Checks one radio row of `groups` (radiogroups whose rows are direct children) and keeps each group one Tab stop
   (the checked row, else its first shown row), arrow keys moving focus within it. Arrows don't check, since checking
   loads a model or switches the language; Space or Enter does. Call the mark again after hiding rows. */
export const createCheck = (...groups: HTMLElement[]): Mark => {
  let checked: HTMLButtonElement | null = null;
  const rove = (group: HTMLElement, stop: HTMLButtonElement | null): void => {
    const rows = shownRadios(group);
    const target = stop && rows.includes(stop) ? stop : rows[0];
    for (const row of rows) {
      setAttr(row, 'tabindex', row === target ? '0' : '-1');
    }
  };
  for (const group of groups) {
    group.addEventListener('keydown', (e) => {
      const forward = group.matches(':dir(rtl)') ? 'ArrowLeft' : 'ArrowRight';
      const back = forward === 'ArrowRight' ? 'ArrowLeft' : 'ArrowRight';
      const step =
        e.key === 'ArrowDown' || e.key === forward
          ? 1
          : e.key === 'ArrowUp' || e.key === back
            ? -1
            : 0;
      const rows = shownRadios(group);
      const i = rows.findIndex((row) => row === e.target);
      if (step === 0 || i < 0) {
        return;
      }
      e.preventDefault();
      const next = rows[(i + step + rows.length) % rows.length];
      rove(group, next);
      next.focus();
    });
  }

  return (next) => {
    if (checked && checked !== next) {
      setAttr(checked, 'aria-checked', 'false');
    }
    if (next) {
      setAttr(next, 'aria-checked', 'true');
    }
    checked = next;
    for (const group of groups) {
      rove(group, next);
    }
  };
};

export const createLoading = (): Mark => {
  let loading: HTMLButtonElement | null = null;
  const spinner = (<Spinner />) as SVGSVGElement;

  return (next) => {
    if (next === loading) {
      return;
    }
    if (loading) {
      setClass(loading, 'is-loading', false);
      setAttr(loading, 'aria-busy', null);
    }
    if (next) {
      setClass(next, 'is-loading', true);
      setAttr(next, 'aria-busy', 'true');
      next.insertBefore(spinner, next.lastChild);
    } else {
      spinner.remove();
    }
    loading = next;
  };
};

export const createEnhancement = (ctx: Ctx): Page => {
  let list!: HTMLDivElement;
  const rows = new Map<string, HTMLButtonElement>();
  const load = createLoading();
  const pick = (id: string | null): void => {
    store.micConfig.enhancement = id;
    post({ type: 'setEnhancement', value: id });
    ctx.update('mic');
  };

  const el = (
    <div class="n-page">
      <section class="n-group">
        <div
          class="n-list"
          role="radiogroup"
          l:aria-label="mic.enhancement"
          ref={list}
        />
      </section>
    </div>
  ) as HTMLDivElement;
  const check = createCheck(list);

  rows.set(
    '',
    Choice('radio', bindText('mic.off'), () => {
      pick(null);
    }),
  );
  for (const option of store.micCatalog.enhancement) {
    rows.set(
      option.id,
      Choice('radio', bindText(enhancementKey(option.id)), () => {
        pick(option.id);
      }),
    );
  }
  for (const row of rows.values()) {
    list.append(row);
  }

  const render = (): void => {
    check(rows.get(store.micConfig.enhancement ?? '') ?? null);
    const id = store.micLoading.enhancement;
    load(id === null ? null : (rows.get(id) ?? null));
  };

  return { el, sections: { mic: render } };
};
