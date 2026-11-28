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
                const timeInput = firstVis('#time-of-day-trigger input, input[aria-label*="time" i], input[aria-label*="时间"], input[aria-label*="時間"]');
                if (!dateInput) return JSON.stringify({ok: false, wait: true, error: 'missing schedule date input'});
                if (!timeInput) return JSON.stringify({ok: false, wait: true, error: 'missing schedule time input'});
                dateInput.value = localDate;
                dateInput.dispatchEvent(new Event('input', {bubbles: true}));
                dateInput.dispatchEvent(new Event('change', {bubbles: true}));
                timeInput.value = localTime;
                timeInput.dispatchEvent(new Event('input', {bubbles: true}));
                timeInput.dispatchEvent(new Event('change', {bubbles: true}));
                const tzEl = firstVis('#timezone-select-button, select[aria-label*="time zone" i], select[aria-label*="时区"], select[aria-label*="時區"], ytcp-timezone-select');
                if (tzEl && (tzEl.tagName === 'SELECT' || tzEl.tagName === 'INPUT')) {
                    tzEl.value = offsetLabel;
                    tzEl.dispatchEvent(new Event('change', {bubbles: true}));
                }
                return JSON.stringify({ok: true});
            }
