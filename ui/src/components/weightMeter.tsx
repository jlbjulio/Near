import type { Weight } from '../protocol';

const FILLED: Record<Weight, number> = {
  light: 1,
  medium: 2,
  heavy: 3,
  veryHeavy: 4,
};
const BARS = 4;

export const WeightMeter = (weight: Weight): HTMLSpanElement => {
  const el = (
    <span class="n-meter" role="img" l:aria-label={`mic.weight.${weight}`} />
  ) as HTMLSpanElement;
  for (let i = 0; i < BARS; i++) {
    el.append(
      <span
        class={i < FILLED[weight] ? 'n-meter__bar is-on' : 'n-meter__bar'}
      />,
    );
  }

  return el;
};
