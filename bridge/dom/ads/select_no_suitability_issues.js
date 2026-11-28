() => {
/* studio-wizard-helpers */
                const dialog = document.querySelector("ytcp-uploads-dialog");
                const root = isWizardDialogVisible(dialog) ? dialog : document;
                const candidates = root.querySelectorAll('ytcp-checkbox-lit, input[type="checkbox"], [role="checkbox"], [name="NONE_OF_THE_ABOVE"], [test-id="none-of-the-above"]');
                for (const el of candidates) {
                    const label = [el.getAttribute("aria-label"), el.textContent, ...Array.from(el.labels || [], label => label.textContent)];
                    if (el.id !== "none-of-the-above" && el.getAttribute("name") !== "NONE_OF_THE_ABOVE"
                        && el.getAttribute("test-id") !== "none-of-the-above"
                        && !label.some(value => ["none of the above", "以上皆非", "以上都不是", "以上均不适用"].includes(norm(value)))) continue;
                    if (isVisible(el) && !isDisabled(el)) {
                        const checked = el.hasAttribute('checked') || el.checked === true || el.getAttribute('aria-checked') === 'true';
                        if (!checked) {
                            el.scrollIntoView?.({block: "center"});
                            el.click();
                            return JSON.stringify({ok: false, wait: true, error: 'Studio has not checked "None of the above"'});
                        }
                        return JSON.stringify({ok: true});
                    }
                }
                return JSON.stringify({ok: false, wait: true, error: 'missing ad suitability "None of the above" control'});
            }
