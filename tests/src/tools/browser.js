// Runs in every page. Finds elements the way a person would describe them, and says when they can be used.
// A locator is a list of steps, such as [["css", ".card"], ["visible"], ["nth", 0]].
// An action answers {done: value}, or {wait: reason} if it should be tried again.
globalThis.driver = (() => {
    const ROLES = {
        banner: 'header',
        button: 'button, summary, input:is([type=button], [type=submit], [type=reset], [type=image])',
        checkbox: 'input[type=checkbox]',
        combobox: 'select:not([multiple], [size]), input[list]',
        dialog: 'dialog',
        heading: 'h1, h2, h3, h4, h5, h6',
        img: 'img',
        link: 'a[href], area[href]',
        main: 'main',
        menu: '',
        menuitem: '',
        option: 'option',
        textbox: 'textarea, input:not([list], [type]), input:is([type=text], [type=email], [type=tel], [type=url], [type=""]):not([list])',
    };
    const squash = text => text.replace(/[\u200b\u00ad]/g, '').replace(/\s+/g, ' ').trim();
    const matches = (text, wanted) => {
        if (wanted === null) return true;
        const [kind, value] = Object.entries(wanted)[0];
        return kind === 'exact' ? text === value
            : kind === 'part' ? text.toLowerCase().includes(value.toLowerCase())
            : new RegExp(value).test(text);
    };
    const rendered = element => element.checkVisibility({visibilityProperty: true});
    const visible = element => {
        const {width, height} = element.getBoundingClientRect();
        return rendered(element) && width > 0 && height > 0;
    };
    const hasRole = (element, role) => element.hasAttribute('role')
        ? element.getAttribute('role').trim().split(/\s+/)[0] === role
        : ROLES[role] !== '' && element.matches(ROLES[role]);
    const byRole = (root, role, name) => [...root.querySelectorAll('[role]' + (ROLES[role] && ', ' + ROLES[role]))]
        .filter(element => hasRole(element, role) && !element.closest('[aria-hidden=true]') && rendered(element)
            && matches(squash(element.computedName ?? ''), name));
    // The innermost elements with this text.
    const byText = (root, wanted) => {
        const found = element => !element.matches('script, noscript, style') && matches(squash(element.textContent), wanted);
        return [...root.querySelectorAll('body *')].filter(element => found(element) && ![...element.children].some(found));
    };
    const unique = elements => [...new Set(elements)]
        .sort((a, b) => a.compareDocumentPosition(b) & Node.DOCUMENT_POSITION_FOLLOWING ? -1 : 1);

    const STEPS = {
        css: (found, selector) => unique(found.flatMap(root => [...root.querySelectorAll(selector)])),
        role: (found, role, name) => unique(found.flatMap(root => byRole(root, role, name))),
        text: (found, wanted) => unique(found.flatMap(root => byText(root, wanted))),
        inside: (found, steps) => unique(found.flatMap(root => all(steps, [root]))),
        or: (found, steps) => unique([...found, ...all(steps)]),
        visible: found => found.filter(visible),
        having: (found, steps) => found.filter(element => all(steps, [element]).length),
        having_text: (found, wanted) => found.filter(element => matches(squash(element.textContent), wanted)),
        nth: (found, index) => found.slice(index).slice(0, 1),
    };
    const all = (steps, found = [document]) =>
        steps.reduce((elements, [step, ...rest]) => STEPS[step](elements, ...rest), found);
    const one = steps => {
        const found = all(steps);
        if (found.length > 1) throw new Error(`${found.length} elements match`);
        return found[0];
    };

    const is = (steps, state) => {
        const element = one(steps);
        const good = {
            attached: () => element, detached: () => !element,
            visible: () => element && visible(element), hidden: () => !element || !visible(element),
        }[state]();
        return good ? {done: true} : {wait: `it is not ${state}`};
    };
    const read = (steps, use) => {
        const element = one(steps);
        return element ? {done: use(element) ?? null} : {wait: 'no element matches'};
    };
    const obstacle = (element, enabled) => !element ? 'no element matches'
        : !visible(element) ? 'it is not visible'
        : enabled && (element.matches(':disabled') || element.closest('[aria-disabled=true]')) ? 'it is disabled'
        : null;
    const frame = () => new Promise(requestAnimationFrame);
    // Whether the element, or something around it such as a menu that opens, is in a transition.
    const animated = element => document.getAnimations().some(({playState, effect}) => playState === 'running'
        && effect.target.contains(element) && effect.getComputedTiming().endTime < Infinity);

    let release = () => false;
    // Scrolls to an element and returns the point to click once nothing moves or covers it. Until
    // `released`, the page sees no click that would land on something else because the layout shifted.
    const aim = async (steps, enabled, attempt) => {
        const element = one(steps);
        const reason = obstacle(element, enabled);
        if (reason) return {wait: reason};
        const place = () => JSON.stringify(element.getBoundingClientRect());
        await frame();
        const before = place();
        await frame();
        if (place() !== before || animated(element)) return {wait: 'it is moving'};
        // A sticky header may cover it after the shortest scroll.
        const block = [null, 'end', 'center', 'start'][attempt % 4];
        if (block) element.scrollIntoView({block, inline: block, behavior: 'instant'});
        else element.scrollIntoViewIfNeeded();
        const boxes = [...element.getClientRects()].map(({left, top, right, bottom}) => ({
            left: Math.max(left, 0), top: Math.max(top, 0),
            right: Math.min(right, innerWidth), bottom: Math.min(bottom, innerHeight),
        }));
        const box = boxes.find(({left, top, right, bottom}) => right - left > 0.99 && bottom - top > 0.99);
        if (!box) return {wait: 'it is outside the window'};
        const [x, y] = [(box.left + box.right) / 2, (box.top + box.bottom) / 2];
        const target = element.matches('input, textarea, select') ? element
            : element.closest('button, [role=button], a, [role=link]') ?? element;
        const hit = document.elementFromPoint(x, y);
        if (!target.contains(hit)) return {wait: `${hit?.cloneNode().outerHTML} covers it`};
        release();
        let missed;
        const guard = event => {
            if (!event.isTrusted) return;
            missed ??= !event.composedPath().includes(target);
            if (missed) {
                event.preventDefault();
                event.stopImmediatePropagation();
            }
        };
        const events = ['pointerdown', 'mousedown', 'pointerup', 'mouseup', 'click'];
        events.forEach(name => addEventListener(name, guard, true));
        release = () => {
            events.forEach(name => removeEventListener(name, guard, true));
            release = () => false;
            return missed ?? false;
        };
        return {done: [x, y]};
    };
    // Focuses a field and selects its text, so typing replaces it.
    const edit = steps => {
        const element = one(steps);
        const reason = obstacle(element, true) ?? (element.readOnly ? 'it is read-only' : null);
        if (reason) return {wait: reason};
        element.select();
        element.focus();
        return {done: null};
    };
    const choose = (steps, wanted) => {
        const element = one(steps);
        const reason = obstacle(element, true);
        if (reason) return {wait: reason};
        const option = [...element.options].find((option, index) => wanted === index
            || wanted === option.value || wanted === squash(option.label));
        if (!option || option.disabled) return {wait: `it does not offer ${wanted}`};
        option.selected = true;
        element.dispatchEvent(new Event('input', {bubbles: true, composed: true}));
        element.dispatchEvent(new Event('change', {bubbles: true}));
        return {done: null};
    };
    return {all, is, read, aim, edit, choose, released: () => release()};
})();
// A service worker would answer requests that the tests want to see.
if (globalThis.ServiceWorkerContainer) ServiceWorkerContainer.prototype.register = async () => {};
