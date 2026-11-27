() => {
/* studio-wizard-helpers */
                for (const el of document.querySelectorAll('#submit-questionnaire-button, ytcp-button[label="Submit rating"], ytcp-button[label="提交评分"], ytcp-button[label="提交評分"], [test-id="submit-rating"]')) {
                    if (isVisible(el)) {
                        if (isDisabled(el)) {
                            return JSON.stringify({ok: false, wait: true, error: 'ad suitability "Submit rating" button is disabled'});
                        }
                        el.click();
                        return JSON.stringify({ok: true});
                    }
                }
                return JSON.stringify({ok: false, wait: true, error: 'missing ad suitability "Submit rating" button'});
            }
