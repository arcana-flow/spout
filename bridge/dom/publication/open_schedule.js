(expanded) => {
/* studio-wizard-helpers */
                const dlg = document.querySelector('ytcp-uploads-dialog');
                const root = (dlg && isWizardDialogVisible(dlg)) ? dlg : document;
                const scheduler = root.querySelector('#publish-from-private-non-sponsor-selector');
                if (scheduler && isVisible(scheduler)) return JSON.stringify({ok: true});
                for (const radio of root.querySelectorAll('#schedule-radio-button, tp-yt-paper-radio-button[name="SCHEDULE"]')) {
                    if (isVisible(radio) && !isDisabled(radio)) {
                        if (!isCheckedRadio(radio)) radio.click();
                        return JSON.stringify({ok: true});
                    }
                }
                const trigger = root.querySelector('#second-container-expand-button');
                if (!expanded && trigger && isUsable(trigger)
                    && trigger.getAttribute('aria-label') === 'Click to expand') {
                    trigger.click();
                    return JSON.stringify({ok: false, wait: true, expanded: true, mutated: true});
                }
                return JSON.stringify({ok: false, wait: true, error: 'missing Schedule radio button'});
            }
