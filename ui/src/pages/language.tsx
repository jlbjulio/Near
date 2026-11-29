import { setHidden, setText } from '../dom';
import { post } from '../host';
import { t } from '../i18n';
import { Icon } from '../icons';
import { store } from '../state';
import { createCheck } from './enhancement';
import type { Ctx, Page } from './page';

type Row = { el: HTMLButtonElement; hay: string };

export const createLanguage = (ctx: Ctx): Page => {
  let search!: HTMLInputElement;
  let auto!: HTMLButtonElement;
  let windowsName!: HTMLSpanElement;
  let autoList!: HTMLDivElement;
  let list!: HTMLDivElement;
  let none!: HTMLParagraphElement;
  const rows: Row[] = [];
  const byCode = new Map<string, HTMLButtonElement>();
  const checkedRow = (): HTMLButtonElement | null =>
    store.language === '' ? auto : (byCode.get(store.language) ?? null);

  const pick = (code: string): void => {
    if (code !== store.language) {
      store.language = code;
      post({ type: 'setLanguage', code });
      ctx.update('langs', 'windows');
    }
  };
  const filter = (): void => {
    const query = search.value.trim();
    const q = query.toLowerCase();
    let visible = 0;
    for (const row of rows) {
      const show = !q || row.hay.includes(q);
      setHidden(row.el, !show);
      visible += show ? 1 : 0;
    }
    setHidden(none, visible > 0);
    if (visible === 0) {
      setText(none, t('lang.noMatch', { query }));
    }
    // The list's Tab stop may have just been hidden.
    check(checkedRow());
  };

  const el = (
    <div class="n-page">
      <div class="n-search">
        <Icon name="search" class="n-search__icon" />
        <input
          class="n-search__input"
          type="search"
          l:aria-label="lang.search"
          l:placeholder="lang.search"
          ref={search}
          oninput={filter}
          onkeydown={(e) => {
            if (e.key === 'Escape' && search.value) {
              e.stopPropagation();
            }
          }}
        />
      </div>
      <section class="n-group">
        <div
          class="n-list"
          role="radiogroup"
          l:aria-label="lang.title"
          ref={autoList}
        >
          <button
            type="button"
            class="n-row n-choice"
            role="radio"
            aria-checked="false"
            ref={auto}
            onclick={() => {
              pick('');
            }}
          >
            <span class="n-row__lead">
              <Icon name="globe" />
            </span>
            <span class="n-row__text">
              <span class="n-row__title" l:text="lang.sameAsWindows" />
              <span class="n-row__desc" ref={windowsName} />
            </span>
            <Icon name="check" class="n-row__check" />
          </button>
        </div>
      </section>
      <section class="n-group">
        <h2 class="n-group__title" l:text="lang.all" />
        <div
          class="n-list"
          role="radiogroup"
          l:aria-label="lang.all"
          ref={list}
        >
          <p class="n-empty-note" hidden ref={none} />
        </div>
        <p class="n-group__foot" l:text="lang.foot" />
      </section>
    </div>
  ) as HTMLDivElement;
  // "Same as Windows" and the list sit in separate sections, so they stay two radiogroups sharing one checked row.
  const check = createCheck(autoList, list);

  for (const l of store.languages.toSorted((a, b) =>
    a.engName.localeCompare(b.engName),
  )) {
    let title!: HTMLSpanElement;
    const row = (
      <button
        type="button"
        class="n-row n-choice"
        role="radio"
        aria-checked="false"
        onclick={() => {
          pick(l.code);
        }}
      >
        <span class="n-row__text">
          <span class="n-row__title" ref={title}>
            {l.originalName}
          </span>
          <span class="n-row__desc">{l.engName}</span>
        </span>
        <Icon name="check" class="n-row__check" />
      </button>
    ) as HTMLButtonElement;
    title.lang = l.code;
    list.insertBefore(row, none);
    rows.push({
      el: row,
      hay: `${l.originalName}\n${l.engName}`.toLowerCase(),
    });
    byCode.set(l.code, row);
  }
  setText(windowsName, store.windowsLanguageName);

  return {
    el,
    sections: {
      langs: () => {
        check(checkedRow());
        if (!none.hidden) {
          filter();
        }
      },
    },
    leave: () => {
      search.value = '';
      filter();
    },
  };
};
