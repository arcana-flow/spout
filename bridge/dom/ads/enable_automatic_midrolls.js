(enable) => {
/* studio-wizard-helpers */
                    if (midrollsIneligible()) return JSON.stringify({ok: true, status: 'ineligible'});
                    for (const el of document.querySelectorAll('#auto-midrolls-checkbox, #auto-midrolls-radio, [name="AUTO_MIDROLLS"]')) {
                        if (!isVisible(el)) continue;
                        const checked = isCheckedRadio(el);
                        if (enable && !checked && !isDisabled(el)) el.click();
                        return JSON.stringify({ok: true, enabled: checked});
                    }
                    return JSON.stringify({ok: true, enabled: false});
                }
