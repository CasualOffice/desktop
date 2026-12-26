// Copyright 2026 Casual Office
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

import { test, expect } from '@playwright/test';
import { mockTauri } from './_setup';

// Civil calendar boundaries, not elapsed hours: the March clock change
// produces a 23-hour interval between local midnights.
test.describe('Recent file calendar groups', () => {
  test.use({ timezoneId: 'America/New_York' });

  for (const sample of [
    { now: '2026-03-09T12:00:00-04:00', dates: [
      ['2026-03-09T08:00:00-04:00', 'Today'],
      ['2026-03-08T09:00:00-04:00', 'Yesterday'],
      ['2026-03-01T09:00:00-05:00', 'Earlier this month'],
      ['2026-02-06T09:00:00-05:00', 'Older'],
    ] },
    { now: '2026-11-02T12:00:00-05:00', dates: [
      ['2026-11-02T08:00:00-05:00', 'Today'],
      ['2026-11-01T09:00:00-05:00', 'Yesterday'],
      ['2026-10-31T09:00:00-04:00', 'Earlier this week'],
      ['2026-10-03T09:00:00-04:00', 'Earlier this month'],
    ] },
  ]) {
    test(`classifies recents on ${sample.now.slice(0, 10)} across clock changes`, async ({ page }) => {
      await page.clock.setFixedTime(new Date(sample.now));
      await mockTauri(page, {
        recents: sample.dates.map(([date], i) => ({
          path: `/docs/report-${i}.docx`,
          kind: 'docx',
          last_opened: Date.parse(date) / 1000,
          pinned: false,
        })),
      });
      await page.goto('/');
      await expect(page.locator('.recent-card')).toHaveCount(sample.dates.length);
      for (const [i, [, group]] of sample.dates.entries()) {
        const section = page.locator('.recent-group').filter({ has: page.getByRole('heading', { name: group, exact: true }) });
        await expect(section.locator('.recent-card').filter({ hasText: `report-${i}.docx` })).toHaveCount(1);
      }
    });
  }
});
