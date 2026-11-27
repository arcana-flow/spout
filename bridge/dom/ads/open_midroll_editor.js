() => {
/* studio-wizard-helpers */
                    const firstUsable = (sel) => {
                        for (const el of document.querySelectorAll(sel)) {
                            if (isVisible(el) && !isDisabled(el)) return el;
                        }
                        return null;
                    };
                    // If the mid-roll editor modal is already visible (e.g. opened by branch click), skip re-clicking.
                    if (firstUsable('#ad-break-timestamp-input, input[aria-label*="timestamp" i], input[placeholder*="0:00"]')) {
                        return JSON.stringify({ok: true, status: 'editor_open'});
                    }
                    const manageBtn = firstUsable('#manage-midrolls-button, [test-id="manage-midrolls"]');
                    if (!manageBtn) return JSON.stringify({ok: false, wait: true, error: 'missing mid-roll editor trigger (#manage-midrolls-button)'});
                    manageBtn.click();
                    return JSON.stringify({ok: true, status: 'clicked_manage'});
                }
