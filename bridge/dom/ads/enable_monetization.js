() => {
/* studio-wizard-helpers */
                const firstUsable = (sel) => {
                    for (const el of document.querySelectorAll(sel)) {
                        if (isVisible(el) && !isDisabled(el)) return el;
                    }
                    return null;
                };
                const onRadio = firstUsable('tp-yt-paper-radio-button[name="MONETIZATION_ON"], #radio-on, [test-id="monetization-on"]');
                if (onRadio) {
                    if (!isCheckedRadio(onRadio)) onRadio.click();
                    const doneBtn = firstUsable('#save-button, ytcp-button[label="Done"], ytcp-button[label="完成"], [test-id="monetization-done"]');
                    if (!doneBtn) return JSON.stringify({ok: false, wait: true, error: 'missing monetization Done button'});
                    doneBtn.click();
                    return JSON.stringify({ok: true, status: 'done'});
                }
                const trigger = firstUsable('ytcp-video-monetization #trigger, ytcp-video-monetization ytcp-dropdown-trigger, #monetization-dropdown-trigger, [test-id="monetization-dropdown"]');
                if (trigger) {
                    trigger.click();
                    return JSON.stringify({ok: true, status: 'opened_dropdown'});
                }
                return JSON.stringify({ok: false, wait: true, error: 'missing monetization ON control'});
            }
