/* Legal page and the one-line footer that links to it. The license and notices are embedded in the exe; the host
   writes them to %TEMP%\Near and opens them in the default text viewer. */
import { post } from '../host';
import type { LabelKey } from '../i18n';
import { Icon } from '../icons';
import type { Ctx, Page } from './page';

type LegalFoot = { el: HTMLParagraphElement; link: HTMLButtonElement };

export const LegalFoot = (ctx: Ctx): LegalFoot => {
  let link!: HTMLButtonElement;
  const el = (
    <p class="n-group__foot n-legal-foot">
      <span l:text="legal.footer" />{' '}
      <button
        type="button"
        class="n-link n-focusable"
        l:text="legal.link"
        ref={link}
        onclick={() => {
          ctx.go('legal');
        }}
      />
    </p>
  ) as HTMLParagraphElement;

  return { el, link };
};

type Open = { label: LabelKey; name: 'license' | 'notices' };

const Section = (p: {
  title: LabelKey;
  body: LabelKey;
  open?: Open;
}): HTMLElement => {
  let list!: HTMLDivElement;
  const el = (
    <section class="n-group">
      <h2 class="n-group__title" l:text={p.title} />
      <div class="n-list" ref={list}>
        <div class="n-row">
          <span class="n-row__text" l:text={p.body} />
        </div>
      </div>
    </section>
  ) as HTMLElement;

  if (p.open) {
    const { label, name } = p.open;
    list.append(
      <button
        type="button"
        class="n-row n-row--nav"
        onclick={() => {
          post({ type: 'openLegal', name });
        }}
      >
        <span class="n-row__text">
          <span class="n-row__title" l:text={label} />
        </span>
        <span class="n-row__end">
          <Icon name="external" />
        </span>
      </button>,
    );
  }

  return el;
};

export const createLegal = (): Page => {
  const el = (
    <div class="n-page">
      <section
        class="n-disclaimer"
        aria-labelledby="legalAdapterTitle"
      >
        <h2
          class="n-steps__title"
          id="legalAdapterTitle"
          l:text="legal.adapterTitle"
        />
        <p class="n-empty__body" l:text="legal.adapterBody" />
      </section>
      <Section title="legal.notAppleTitle" body="legal.notAppleBody" />
      <Section title="legal.trademarksTitle" body="legal.trademarksBody" />
      <Section title="legal.ownFeaturesTitle" body="legal.ownFeaturesBody" />
      <Section
        title="legal.thirdPartyTitle"
        body="legal.thirdPartyBody"
        open={{ label: 'legal.openNotices', name: 'notices' }}
      />
      <Section
        title="legal.licenseTitle"
        body="legal.licenseBody"
        open={{ label: 'legal.openLicense', name: 'license' }}
      />
      <Section title="legal.warrantyTitle" body="legal.warrantyBody" />
      <Section title="legal.contactTitle" body="legal.contactBody" />
    </div>
  ) as HTMLDivElement;

  return { el, sections: {} };
};
