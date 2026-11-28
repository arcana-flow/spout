() => {
/* studio-wizard-helpers */
                const dlg = document.querySelector('ytcp-uploads-dialog');
                const root = (dlg && isWizardDialogVisible(dlg)) ? dlg : document;
                let next = null;
                for (const el of root.querySelectorAll('#next-button')) {
                    if (isVisible(el)) { next = el; break; }
                }
                if (!next) return JSON.stringify({ok: false, wait: false, error: 'missing Next button (#next-button)'});
                if (isDisabled(next)) {
                    return JSON.stringify({ok: false, wait: true, error: 'Next button (#next-button) is disabled'});
                }
                next.click();
                return JSON.stringify({ok: true});
            }
