() => {
/* studio-wizard-helpers */
                    if (midrollsIneligible()) return JSON.stringify({ok: true, status: 'ineligible'});
                    const firstUsable = (sel) => {
                        for (const el of document.querySelectorAll(sel)) {
                            if (isVisible(el) && !isDisabled(el)) return el;
                        }
                        return null;
                    };
                    // If the mid-roll editor modal is already visible (e.g. opened by branch click), skip re-clicking.
                    if (midrollDialog() || firstUsable('#ad-break-timestamp-input, input[aria-label*="timestamp" i], input[placeholder*="0:00"]')) {
                        return JSON.stringify({ok: true, status: 'editor_open'});
                    }
                    const manageBtn = firstUsable('#manage-midrolls-button, [test-id="manage-midrolls"]')
                        || Array.from(document.querySelectorAll('ytcp-uploads-dialog button, ytcp-uploads-dialog [role="button"], ytcp-uploads-dialog ytcp-button'))
                            .find(el => isUsable(el) && [el.textContent, el.getAttribute('aria-label')]
                                .some(label => ['review mid-roll placement', 'manage ad slots'].includes(norm(label))));
                    if (!manageBtn) return JSON.stringify({ok: false, wait: true, error: 'missing mid-roll editor trigger (#manage-midrolls-button)'});
                    manageBtn.click();
                    return JSON.stringify({ok: true, status: 'clicked_manage'});
                }
