(branchId, select) => {
/* studio-wizard-helpers */
                    const map = {
                        auto_midrolls: '#auto-midrolls-radio, [name="AUTO_MIDROLLS"], [test-id="auto-midrolls"]',
                        manual_midroll_editor: '#manual-midrolls-radio, [name="MANUAL_MIDROLLS"], #manage-midrolls-button, [test-id="manage-midrolls"]'
                    };
                    const fallback = Object.hasOwn(map, branchId) ? map[branchId] : "";
                    const candidates = new Set(document.querySelectorAll('[data-branch-id]'));
                    const fallbackElements = fallback ? new Set(document.querySelectorAll(fallback)) : new Set();
                    for (const el of fallbackElements) candidates.add(el);
                    if (branchId === "manual_midroll_editor" && midrollDialog()) {
                        return JSON.stringify({ok: true, confirmed: true});
                    }
                    for (const el of candidates) {
                        const matches = el.getAttribute('data-branch-id') === branchId
                            || fallbackElements.has(el);
                        if (!matches || !isVisible(el)) continue;
                        const confirmed = isCheckedRadio(el) || el.getAttribute("aria-selected") === "true"
                            || el.getAttribute("aria-pressed") === "true";
                        if (confirmed || !select) return JSON.stringify({ok: true, confirmed});
                        if (!isUsable(el)) continue;
                        el.click();
                        return JSON.stringify({ok: true});
                    }
                    return JSON.stringify({ok: false, error: `missing predefined branch element '${branchId}'`});
                }
