(mode) => {
/* studio-wizard-helpers */
                const dialog = document.querySelector("ytcp-uploads-dialog");
                const root = isWizardDialogVisible(dialog) ? dialog : document;
                const labelMatches = (el, labels) => [el.getAttribute("aria-label"), el.getAttribute("label"), el.textContent]
                    .some(value => labels.includes(norm(value)));
                for (const el of root.querySelectorAll('button, [role="button"], ytcp-button, #submit-questionnaire-button, [test-id="submit-rating"]')) {
                    if (el.id !== "submit-questionnaire-button" && el.getAttribute("test-id") !== "submit-rating"
                        && !labelMatches(el, ["submit rating", "提交评分", "提交評分"])) continue;
                    if (isVisible(el)) {
                        if (mode === "existing" || (mode === "confirm" && !isDisabled(el))) return JSON.stringify({ok: false});
                        if (mode === "confirm") break;
                        if (isDisabled(el)) {
                            return JSON.stringify({ok: false, wait: true, error: 'ad suitability "Submit rating" button is disabled'});
                        }
                        el.click();
                        return JSON.stringify({ok: true});
                    }
                }
                if (mode !== "submit") {
                    const safe = [...root.querySelectorAll("*")].some(el =>
                        labelMatches(el, ["safe for ads", "适合投放广告", "適合投放廣告"]) && isVisible(el));
                    return JSON.stringify({ok: safe});
                }
                return JSON.stringify({ok: false, wait: true, error: 'missing ad suitability "Submit rating" button'});
            }
