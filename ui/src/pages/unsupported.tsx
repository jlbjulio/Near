/* Shown instead of every AirPods page when the PC's only Bluetooth adapters aren't connected over USB (UART, SDIO;
   error B3), which Near can't work with. */
import { setText } from '../dom';
import { bindAttr, t } from '../i18n';
import { Art, Icon } from '../icons';
import { LegalFoot } from './legal';
import type { Ctx, Page } from './page';

export const createUnsupported = (ctx: Ctx): Page => {
  const legal = LegalFoot(ctx);
  const art = Art({ model: 'empty', class: 'n-empty__art' });
  bindAttr(art, 'aria-label', 'art.empty');
  let body!: HTMLParagraphElement;
  let toLanguage!: HTMLButtonElement;
  const el = (
    <div class="n-page">
      <div class="n-empty">
        {art}
        <h1 class="n-empty__title" l:text="adapter.title" />
        <p class="n-empty__body" role="alert" ref={body} />
        <div class="n-empty__actions">
          <button
            type="button"
            class="n-btn n-btn--subtle"
            ref={toLanguage}
            onclick={() => {
              ctx.go('language');
            }}
          >
            <Icon name="globe" />
            <span l:text="lang.title" />
          </button>
        </div>
      </div>
      {legal.el}
    </div>
  ) as HTMLDivElement;

  return {
    el,
    // Hooked to the title section because every section reruns on a language change.
    sections: {
      title: () => {
        setText(body, t('adapter.body', { code: 'B3' }));
      },
    },
    returnFocus: (from) => (from === 'language' ? toLanguage : legal.link),
  };
};
