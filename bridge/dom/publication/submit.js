(visibility, schedule) => {
/* studio-wizard-helpers */
                const dlg = document.querySelector('ytcp-uploads-dialog');
                const root = (dlg && isWizardDialogVisible(dlg)) ? dlg : document;
                if (schedule) {
                    const observe = /* studio-schedule-observation */ null;
                    const live = JSON.parse(observe());
                    if (["schedule_date", "schedule_time", "schedule_tz"].some(key => live[key] !== schedule[key])) {
                        return JSON.stringify({ok: false, error: 'Studio schedule changed before submission'});
                    }
                } else if (visibility) {
                    const radios = Array.from(root.querySelectorAll('tp-yt-paper-radio-button[name]'))
                        .filter(el => isVisible(el) && isCheckedRadio(el));
                    const actual = radios.filter(el => /^(?:PRIVATE|UNLISTED|PUBLIC)$/.test(el.getAttribute("name") || ""));
                    if (actual.length !== 1 || actual[0].getAttribute("name").toLowerCase() !== visibility
                        || radios.some(el => el.getAttribute("name") === "SCHEDULE")) {
                        return JSON.stringify({ok: false, error: 'Studio visibility no longer matches the upload request'});
                    }
                } else {
                    return JSON.stringify({ok: false, error: 'missing Studio submission intent'});
                }
                let done = null;
                for (const el of root.querySelectorAll('#done-button')) {
                    if (isVisible(el)) { done = el; break; }
                }
                if (!done) return JSON.stringify({ok: false, wait: true, error: 'missing submit button (#done-button)'});
                if (isDisabled(done)) {
                    return JSON.stringify({ok: false, wait: true, error: 'submit button (#done-button) is disabled'});
                }
                done.click();
                return JSON.stringify({ok: true});
            }
