() => {
/* studio-wizard-helpers */
                for (const el of document.querySelectorAll('ytcp-checkbox-lit#none-of-the-above, [name="NONE_OF_THE_ABOVE"], [test-id="none-of-the-above"]')) {
                    if (isVisible(el) && !isDisabled(el)) {
                        const checked = el.hasAttribute('checked') || el.checked === true || el.getAttribute('aria-checked') === 'true';
                        if (!checked) el.click();
                        return JSON.stringify({ok: true});
                    }
                }
                return JSON.stringify({ok: false, wait: true, error: 'missing ad suitability "None of the above" control'});
            }
