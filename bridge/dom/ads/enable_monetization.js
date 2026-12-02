(dropdownOpened) => {
/* studio-wizard-helpers */
                const firstUsable = (sel, label) => {
                    for (const el of document.querySelectorAll(sel)) {
                        if (isUsable(el) && (!label || el.getAttribute("aria-label") === label)) return el;
                    }
                    return null;
                };
                const onRadio = firstUsable('tp-yt-paper-radio-button[name="ON"], tp-yt-paper-radio-button[name="MONETIZATION_ON"], #radio-on, [test-id="monetization-on"]');
                const savedStatus = firstUsable('ytcp-video-monetization .text-container');
                const enabledLabels = ['on', '开启', '已开启', '開啟', '已開啟'];
                if (enabledLabels.includes(norm(savedStatus?.textContent)) || (midrollDialog() && isCheckedRadio(onRadio))) {
                    return JSON.stringify({ok: true, status: 'done'});
                }
                if (onRadio) {
                    if (!isCheckedRadio(onRadio)) {
                        onRadio.click();
                        return JSON.stringify({ok: true, status: 'selected_on'});
                    }
                    const doneBtn = firstUsable('#save-button, ytcp-button[label="Done"], ytcp-button[label="完成"], [test-id="monetization-done"], button[aria-label="Done"], button[aria-label="完成"]');
                    if (!doneBtn) return JSON.stringify({ok: false, wait: true, error: 'missing monetization Done button'});
                    doneBtn.click();
                    return JSON.stringify({ok: true, status: 'saved'});
                }
                const trigger = firstUsable('button[aria-label], [role="button"][aria-label]', 'Edit video monetization status')
                    || firstUsable('ytcp-video-monetization [role="button"][aria-label]', '修改视频创收状态')
                    || firstUsable('ytcp-video-monetization #trigger, ytcp-video-monetization ytcp-dropdown-trigger, #monetization-dropdown-trigger, [test-id="monetization-dropdown"]');
                if (trigger && enabledLabels.includes(norm(trigger.textContent))) {
                    return JSON.stringify({ok: true, status: 'done'});
                }
                if (dropdownOpened) return JSON.stringify({ok: false, wait: true, error: 'monetization ON control did not appear after opening dropdown'});
                if (trigger) {
                    trigger.click();
                    return JSON.stringify({ok: true, status: 'opened_dropdown'});
                }
                return JSON.stringify({ok: false, wait: true, error: 'missing monetization ON control'});
            }
