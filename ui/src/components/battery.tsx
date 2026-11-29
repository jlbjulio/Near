/* Battery readout: one cell per part with its glyph, a large percentage and a level bar. `compact` (the popup) drops
   the part name and the ear line; the glyph names the part. */
import { setAttr, setHidden, setText } from '../dom';
import { labelsVersion, t } from '../i18n';
import { Glyph, Icon } from '../icons';
import type { Batteries, Battery } from '../protocol';

type Part = 'left' | 'right' | 'case' | 'max';
type CaseGlyph = 'case-pro' | 'case';
type Cell = {
  update: (bat: Battery, ear: string, caseGlyph: CaseGlyph) => void;
};
type BatteryCells = {
  el: HTMLDivElement;
  update: (
    bat: Batteries | null,
    ears: { left: string; right: string },
    caseGlyph: CaseGlyph,
  ) => boolean;
};

const GLYPH = { left: 'bud-left', right: 'bud-right', max: 'max' } as const;

const createCell = (
  part: Part,
  compact: boolean,
  parent: HTMLElement,
): Cell => {
  let head!: HTMLDivElement;
  let fill!: HTMLDivElement;
  let bolt!: HTMLSpanElement;
  let pct!: HTMLSpanElement;
  let caseGlyph: CaseGlyph = 'case-pro';
  let glyph: Element = (
    <Glyph name={part === 'case' ? caseGlyph : GLYPH[part]} />
  );
  let key = '';
  const el = (
    <div class="n-cell" role="img" hidden>
      <div class="n-cell__head" aria-hidden="true" ref={head}>
        {glyph}
      </div>
      <div class="n-cell__value" aria-hidden="true">
        <span class="n-cell__pct" ref={pct} />
        <span class="n-cell__bolt" hidden ref={bolt}>
          <Icon name="bolt" />
        </span>
      </div>
      <div class="n-cell__bar" aria-hidden="true">
        <div class="n-cell__fill" ref={fill} />
      </div>
    </div>
  ) as HTMLDivElement;
  parent.append(el);
  let label: HTMLSpanElement | null = null;
  let earLine: HTMLDivElement | null = null;
  if (!compact) {
    label = (<span class="n-cell__label" />) as HTMLSpanElement;
    head.append(label);
    earLine = (
      <div class="n-cell__ear" aria-hidden="true" hidden />
    ) as HTMLDivElement;
    el.append(earLine);
  }

  return {
    update: (bat, ear, nextCase) => {
      setHidden(el, !bat);
      if (!bat) {
        return;
      }
      if (part === 'case' && nextCase !== caseGlyph) {
        caseGlyph = nextCase;
        const next = <Glyph name={nextCase} />;
        glyph.replaceWith(next);
        glyph = next;
      }
      const nextKey = `${bat.pct}|${bat.charging}|${ear}|${labelsVersion}`;
      if (nextKey === key) {
        return;
      }
      key = nextKey;
      const level = bat.charging
        ? 'charging'
        : bat.pct < 10
          ? 'low'
          : bat.pct < 30
            ? 'warn'
            : 'ok';
      el.className = `n-cell n-cell--${level}`;
      fill.style.transform = `scaleX(${Math.max(0, Math.min(100, bat.pct)) / 100})`;
      setHidden(bolt, !bat.charging);
      const name = t(`battery.${part}`);
      setText(pct, t('battery.pct', { pct: bat.pct }));
      if (label && earLine) {
        const second =
          part === 'case' ? (bat.charging ? t('battery.charging') : '') : ear;
        setText(label, name);
        setText(earLine, second);
        setHidden(earLine, !second);
      }
      let sr = t('battery.sr', { part: name, pct: bat.pct });
      if (bat.charging) {
        sr += `, ${t('battery.charging').toLowerCase()}`;
      }
      if (ear) {
        sr += `, ${ear.toLowerCase()}`;
      }
      setAttr(el, 'aria-label', sr);
    },
  };
};

export const createBatteries = (compact: boolean): BatteryCells => {
  const el = (
    <div class={compact ? 'n-cells n-cells--compact' : 'n-cells'} />
  ) as HTMLDivElement;
  const left = createCell('left', compact, el);
  const right = createCell('right', compact, el);
  const box = createCell('case', compact, el);
  const max = createCell('max', compact, el);

  return {
    el,
    update: (bat, ears, caseGlyph) => {
      left.update(bat?.left ?? null, ears.left, caseGlyph);
      right.update(bat?.right ?? null, ears.right, caseGlyph);
      box.update(bat?.case ?? null, '', caseGlyph);
      max.update(bat?.headphone ?? null, '', caseGlyph);

      return !!bat && !!(bat.left ?? bat.right ?? bat.case ?? bat.headphone);
    },
  };
};
