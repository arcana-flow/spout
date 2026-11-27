(branchId) => {
/* studio-wizard-helpers */
                    const map = {
                        auto_midrolls: '#auto-midrolls-radio, [name="AUTO_MIDROLLS"], [test-id="auto-midrolls"]',
                        manual_midroll_editor: '#manual-midrolls-radio, [name="MANUAL_MIDROLLS"], #manage-midrolls-button, [test-id="manage-midrolls"]'
                    };
                    const fallback = Object.hasOwn(map, branchId) ? map[branchId] : "";
                    const candidates = new Set(document.querySelectorAll('[data-branch-id], [test-id]'));
                    const fallbackElements = fallback ? new Set(document.querySelectorAll(fallback)) : new Set();
                    for (const el of fallbackElements) candidates.add(el);
                    for (const el of candidates) {
                        const matches = el.getAttribute('data-branch-id') === branchId
                            || el.getAttribute('test-id') === branchId || fallbackElements.has(el);
                        if (!matches) continue;
                        if (isVisible(el) && !isDisabled(el)) {
                            el.click();
                            return JSON.stringify({ok: true});
                        }
                    }
                    return JSON.stringify({ok: false, error: `missing predefined branch element '${branchId}'`});
                }
