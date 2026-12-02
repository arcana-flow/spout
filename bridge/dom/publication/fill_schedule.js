(localDate, localTime, offsetLabel) => {
/* studio-wizard-helpers */
                const dlg = document.querySelector('ytcp-uploads-dialog');
                const root = (dlg && isWizardDialogVisible(dlg)) ? dlg : document;
                const firstVis = (sel) => {
                    for (const el of root.querySelectorAll(sel)) {
                        if (isVisible(el) && !isDisabled(el)) return el;
                    }
                    return null;
                };
                const dateInput = firstVis('#datepicker-trigger input, ytcp-date-picker input, input[aria-label*="date" i], input[aria-label*="日期"]');
                const timeInput = firstVis('#time-of-day-trigger input, #time-of-day-container input, input[aria-label*="time" i], input[aria-label*="时间"], input[aria-label*="時間"]');
                if (!timeInput) return JSON.stringify({ok: false, wait: true, error: 'missing schedule time input'});
                if (dateInput) {
                    dateInput.value = localDate;
                    dateInput.dispatchEvent(new Event('input', {bubbles: true}));
                    dateInput.dispatchEvent(new Event('change', {bubbles: true}));
                } else {
                    const trigger = firstVis('#datepicker-trigger [role="button"]');
                    if (!trigger) return JSON.stringify({ok: false, wait: true, error: 'missing schedule date input'});
                    const [year, month, day] = localDate.split('-').map(Number);
                    const date = new Date(year, month - 1, day);
                    const locale = document.documentElement.lang || navigator.language;
                    const dateLabels = ['medium', 'long'].map(dateStyle =>
                        new Intl.DateTimeFormat(locale, {dateStyle}).format(date));
                    if (!dateLabels.includes(trigger.textContent.trim())) {
                        const calendar = [...document.querySelectorAll('ytcp-scrollable-calendar')].find(isVisible);
                        if (!calendar) {
                            trigger.click();
                            return JSON.stringify({ok: false, wait: true, mutated: true, error: 'waiting for schedule calendar'});
                        }
                        const monthLabels = ['short', 'long'].map(month =>
                            new Intl.DateTimeFormat(locale, {year: 'numeric', month}).format(date));
                        const targetMonth = [...calendar.querySelectorAll('.calendar-month')]
                            .find(el => monthLabels.includes(el.getAttribute('aria-label')));
                        const targetDay = targetMonth && [...targetMonth.querySelectorAll('.calendar-day')]
                            .find(el => el.textContent.trim() === String(day) && isUsable(el));
                        if (!targetDay) return JSON.stringify({ok: false, wait: true, error: 'requested schedule date is unavailable in the calendar'});
                        targetDay.click();
                        return JSON.stringify({ok: false, wait: true, mutated: true, error: 'waiting for Studio to apply the date'});
                    }
                }
                timeInput.focus?.();
                timeInput.value = localTime;
                timeInput.dispatchEvent(new Event('input', {bubbles: true}));
                timeInput.dispatchEvent(new Event('change', {bubbles: true}));
                timeInput.blur?.();
                const tzEl = firstVis('#timezone-select-button, select[aria-label*="time zone" i], select[aria-label*="时区"], select[aria-label*="時區"], ytcp-timezone-select');
                if (tzEl && (tzEl.tagName === 'SELECT' || tzEl.tagName === 'INPUT')) {
                    tzEl.value = offsetLabel;
                    tzEl.dispatchEvent(new Event('change', {bubbles: true}));
                }
                return JSON.stringify({ok: true});
            }
