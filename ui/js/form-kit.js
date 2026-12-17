// What the add, edit and settings forms share: looking up their own
// controls, showing an error, and saving once at a time.

/**
 * Render `html`, one form, into `root`. Listeners and lookups use that form,
 * never `root`: the page container is reused, so anything bound to it would
 * outlive the form, and a late async load would write into another page.
 * `onResize()` runs whenever the form's height may have changed.
 */
export function formKit(root, html, onResize) {
  root.innerHTML = html;
  const el = root.querySelector("form");
  const error = el.querySelector('.form-error[role="alert"]');
  const submit = el.querySelector('[type="submit"]');

  function resized() {
    if (el.isConnected) {
      onResize();
    }
  }

  function showError(message) {
    error.textContent = message;
    error.hidden = !message;
    resized();
  }

  return {
    el,
    $: (id) => el.querySelector(`#${id}`),
    resized,
    showError,
    /** Run `save` on submit, the button disabled meanwhile; what it throws is shown. */
    onSubmit(save) {
      el.addEventListener("submit", async (e) => {
        e.preventDefault();
        showError("");
        submit.disabled = true;
        try {
          await save();
        } catch (err) {
          showError(String(err));
        } finally {
          submit.disabled = false;
        }
      });
    },
  };
}

/** An on/off switch. */
export function toggle(id, checked = false) {
  return `<label class="toggle"><input type="checkbox" id="${id}"${checked ? " checked" : ""}><span></span></label>`;
}

/** The end of every form: its error line and its submit button. */
export function formFooter(label) {
  return `<p class="form-error" role="alert" hidden></p>
    <button type="submit" class="pill primary wide">${label}</button>`;
}
