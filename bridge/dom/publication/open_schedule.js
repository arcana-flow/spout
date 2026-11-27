() => {
/* studio-wizard-helpers */
                const dlg = document.querySelector('ytcp-uploads-dialog');
                const root = (dlg && isWizardDialogVisible(dlg)) ? dlg : document;
                for (const radio of root.querySelectorAll('#schedule-radio-button, tp-yt-paper-radio-button[name="SCHEDULE"]')) {
                    if (isVisible(radio) && !isDisabled(radio)) {
                        radio.click();
                        return JSON.stringify({ok: true});
                    }
                }
                return JSON.stringify({ok: false, wait: true, error: 'missing Schedule radio button'});
            }
