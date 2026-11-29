import { PairSteps } from '../components/common';
import { post } from '../host';
import { Icon } from '../icons';
import type { Page } from './page';

export const createPairGuide = (): Page => {
  const el = (
    <div class="n-page">
      <div class="n-empty">
        <PairSteps />
        <div class="n-empty__actions">
          <button
            type="button"
            class="n-btn n-btn--primary n-btn--lg n-btn--block"
            onclick={() => {
              post({ type: 'openAddDevice' });
            }}
          >
            <Icon name="bluetooth" />
            <span l:text="pair.addDevice" />
          </button>
        </div>
      </div>
    </div>
  ) as HTMLDivElement;

  return { el, sections: {} };
};
