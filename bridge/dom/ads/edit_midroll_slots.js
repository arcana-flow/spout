(operation, timestamp) => {
/* studio-wizard-helpers */
                    const firstUsable = (selector) =>
                        Array.from(document.querySelectorAll(selector)).find(el => isVisible(el) && !isDisabled(el));
                    const input = firstUsable('#ad-break-timestamp-input, input[aria-label*="timestamp" i], input[placeholder*="0:00"]');
                    const seconds = value => {
                        const stamp = String(value || "").trim().match(/^\d{1,3}(?::\d{2}){1,2}(?:\.0+)?$/);
                        if (!stamp) return null;
                        return stamp[0].split(":").reduce((total, part) => total * 60 + Number(part), 0);
                    };
                    const slots = Array.from(document.querySelectorAll(
                        'ytcp-ad-break-row, ytcp-video-ad-break, [data-ad-break-timestamp], [test-id="ad-break-row"]'
                    )).filter(isVisible).map(row => seconds(
                        row.getAttribute("data-ad-break-timestamp") ||
                        row.querySelector('[test-id="ad-break-timestamp"], .ad-break-timestamp, input')?.value ||
                        row.querySelector('[test-id="ad-break-timestamp"], .ad-break-timestamp')?.textContent ||
                        row.textContent
                    )).filter(slot => slot !== null);
                    const automatic = Array.from(document.querySelectorAll(
                        '#auto-midrolls-checkbox, [name="AUTO_MIDROLLS"]'
                    )).find(isVisible);
                    const add = firstUsable('#add-ad-break-button, [test-id="add-ad-break"]');
                    if (operation === "inspect") {
                        return JSON.stringify({ok: true, open: Boolean(input), slots, addEnabled: Boolean(add),
                            automatic: Boolean(automatic && isCheckedRadio(automatic))});
                    }
                    if (!input) return JSON.stringify({ok: false, error: "mid-roll editor is not ready"});
                    if (operation === "manual") {
                        if (automatic && isCheckedRadio(automatic) && !isDisabled(automatic)) automatic.click();
                    } else if (operation === "enter") {
                        input.value = timestamp;
                        input.dispatchEvent(new Event('input', {bubbles: true}));
                        input.dispatchEvent(new Event('change', {bubbles: true}));
                    } else if (operation === "add") {
                        if (!add || seconds(input.value) !== seconds(timestamp)) {
                            return JSON.stringify({ok: false, error: "Studio rejected the mid-roll timestamp"});
                        }
                        add.click();
                    } else {
                        const save = firstUsable('#save-midrolls-button, [test-id="save-midrolls"], #continue-button');
                        if (!save) return JSON.stringify({ok: false, error: "missing enabled mid-roll editor Save button"});
                        save.click();
                    }
                    return JSON.stringify({ok: true});
                }
