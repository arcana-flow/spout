() => {
/* studio-wizard-helpers */
                const dialog = document.querySelector("ytcp-uploads-dialog");
                const root = isWizardDialogVisible(dialog) ? dialog : document;
                const candidates = root.querySelectorAll('ytcp-checkbox-lit, input[type="checkbox"], [role="checkbox"], [name="NONE_OF_THE_ABOVE"], [test-id="none-of-the-above"]');
                for (const el of candidates) {
                    const label = [el.getAttribute("aria-label"), el.textContent, ...Array.from(el.labels || [], label => label.textContent)];
                    if (el.id !== "none-of-the-above" && el.getAttribute("name") !== "NONE_OF_THE_ABOVE"
                        && el.getAttribute("test-id") !== "none-of-the-above"
                        && !label.some(value => ["none of the above", "以上皆非", "以上都不是", "以上都没有", "以上均不适用"].includes(norm(value)))) continue;
                    const control = el.querySelector('[role="checkbox"]') || el;
                    if (isVisible(control) && !isDisabled(control)) {
                        const checked = control.hasAttribute('checked') || control.checked === true || control.getAttribute('aria-checked') === 'true';
                        if (!checked) {
                            control.scrollIntoView?.({block: "center"});
                            control.click();
                            return JSON.stringify({ok: false, wait: true, mutated: true, error: 'Studio has not checked "None of the above"'});
                        }
                        return JSON.stringify({ok: true});
                    }
                }
                return JSON.stringify({ok: false, wait: true, error: 'missing ad suitability "None of the above" control'});
            }
