(branchId) => {
/* studio-wizard-helpers */
                    const map = {
                        auto_midrolls: '#auto-midrolls-radio, [name="AUTO_MIDROLLS"], [test-id="auto-midrolls"]',
                        manual_midroll_editor: '#manual-midrolls-radio, [name="MANUAL_MIDROLLS"], #manage-midrolls-button, [test-id="manage-midrolls"]'
                    };
                    const sel = `[data-branch-id="${branchId}"], [test-id="${branchId}"], #${branchId}` + (map[branchId] ? `, ${map[branchId]}` : '');
                    for (const el of document.querySelectorAll(sel)) {
                        if (isVisible(el) && !isDisabled(el)) {
                            el.click();
                            return JSON.stringify({ok: true});
                        }
                    }
                    return JSON.stringify({ok: false});
                }
