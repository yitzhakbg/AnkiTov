// AnkiTov class join — public waiting-room page script (T-326).
// Served same-origin at /join/join.js so the page needs no inline script
// (the app's CSP allows `script-src 'self'`).
(function () {
  'use strict';

  var app = document.getElementById('join-app');
  if (!app) return;

  var code = app.getAttribute('data-code') || '';
  var base = '/api/v1/public/join/' + encodeURIComponent(code);

  var $ = function (id) { return document.getElementById(id); };
  var form = $('join-form');
  var nameInput = $('proposed-name');
  var identifierField = $('identifier-field');
  var identifierInput = $('identifier');
  var errorBox = $('join-error');
  var submitBtn = $('join-submit');
  var pendingBox = $('join-pending');
  var approvedBox = $('join-approved');
  var rejectedBox = $('join-rejected');
  var mergedBox = $('join-merged');
  var closedBox = $('join-closed');

  var pollTimer = null;

  function show(el, on) {
    if (el) { if (on) { el.removeAttribute('hidden'); } else { el.setAttribute('hidden', ''); } }
  }

  function showOnly(which) {
    show(form, which === 'form');
    show(pendingBox, which === 'pending');
    show(approvedBox, which === 'approved');
    show(rejectedBox, which === 'rejected');
    show(mergedBox, which === 'merged');
    show(closedBox, which === 'closed');
  }

  function setError(msg) {
    if (!errorBox) return;
    errorBox.textContent = msg || '';
    show(errorBox, !!msg);
  }

  function readJson(res) {
    return res.json().catch(function () { return {}; });
  }

  function errorText(status, data) {
    if (status === 429) {
      return 'Too many attempts. Please wait a minute and try again.';
    }
    if (data && data.error) return String(data.error);
    if (data && data.description) return String(data.description);
    return 'Something went wrong (' + status + '). Please try again.';
  }

  function renderPending(data) {
    showOnly('pending');
    var nameEl = $('pending-name');
    if (nameEl && data && data.proposed_name) nameEl.textContent = data.proposed_name;
    startPolling();
  }

  function renderApproved(data) {
    stopPolling();
    showOnly('approved');
    var nameEl = $('approved-name');
    if (nameEl && data && data.display_name) nameEl.textContent = data.display_name;
    var creds = $('approved-creds');
    if (creds) {
      if (data && data.login) {
        var loginEl = $('approved-login');
        if (loginEl) loginEl.textContent = data.login;
        var codeEl = $('approved-code');
        var codeRow = $('approved-code-row');
        if (codeEl && data.activation_code) {
          codeEl.textContent = data.activation_code;
          show(codeRow, true);
        } else if (codeRow) {
          show(codeRow, false);
        }
        show(creds, true);
      } else {
        show(creds, false);
      }
    }
  }

  function renderRejected(data) {
    stopPolling();
    showOnly('rejected');
    var reasonEl = $('rejected-reason');
    if (reasonEl) reasonEl.textContent = (data && data.reason) ? data.reason : '';
  }

  function renderMerged(data) {
    stopPolling();
    showOnly('merged');
    var nameEl = $('merged-name');
    if (nameEl && data && data.display_name) nameEl.textContent = data.display_name;
  }

  function renderClosed() {
    stopPolling();
    showOnly('closed');
  }

  function stopPolling() {
    if (pollTimer !== null) {
      window.clearInterval(pollTimer);
      pollTimer = null;
    }
  }

  function applyStatus(data) {
    if (!data || !data.status) return;
    if (data.status === 'pending') renderPending(data);
    else if (data.status === 'approved') renderApproved(data);
    else if (data.status === 'rejected') renderRejected(data);
    else if (data.status === 'merged') renderMerged(data);
    else if (data.status === 'closed') renderClosed();
  }

  function pollOnce() {
    fetch(base + '/status', {
      method: 'GET',
      credentials: 'same-origin',
      headers: { 'Accept': 'application/json' }
    }).then(function (res) {
      if (!res.ok) return null;
      return readJson(res);
    }).then(function (data) {
      if (data) applyStatus(data);
    }).catch(function () { /* transient network error — next tick retries */ });
  }

  function startPolling() {
    if (pollTimer !== null) return;
    pollTimer = window.setInterval(pollOnce, 5000);
  }

  if (code) {
    // The page is server-rendered with the identifier field visible only when
    // the class requires it; keep the dataset flag authoritative.
    if (app.getAttribute('data-require-identifier') === 'true') {
      show(identifierField, true);
    }
    if (app.getAttribute('data-mode') === 'closed') {
      renderClosed();
    }
  }

  if (form) {
    form.addEventListener('submit', function (ev) {
      ev.preventDefault();
      setError('');
      if (submitBtn) submitBtn.disabled = true;

      var proposed = (nameInput && nameInput.value ? nameInput.value : '').trim();
      if (!proposed) {
        setError('Please type the name your teacher should use.');
        if (submitBtn) submitBtn.disabled = false;
        if (nameInput) nameInput.focus();
        return;
      }
      var payload = { proposed_name: proposed };
      if (identifierInput && identifierInput.value && identifierInput.value.trim()) {
        payload.identifier = identifierInput.value.trim();
      }

      fetch(base, {
        method: 'POST',
        credentials: 'same-origin',
        headers: { 'Content-Type': 'application/json', 'Accept': 'application/json' },
        body: JSON.stringify(payload)
      }).then(function (res) {
        return readJson(res).then(function (data) {
          return { ok: res.ok, status: res.status, data: data };
        });
      }).then(function (r) {
        if (submitBtn) submitBtn.disabled = false;
        if (!r.ok) {
          setError(errorText(r.status, r.data));
          return;
        }
        if (r.data && r.data.status) {
          applyStatus(r.data);
        } else {
          setError('Something went wrong. Please try again.');
        }
      }).catch(function () {
        if (submitBtn) submitBtn.disabled = false;
        setError('Could not reach the school server. Check that you are on the school Wi-Fi and try again.');
      });
    });
  }

  // Resume an existing request on reload (device cookie).
  if (code && app.getAttribute('data-mode') !== 'closed') {
    fetch(base + '/status', {
      method: 'GET',
      credentials: 'same-origin',
      headers: { 'Accept': 'application/json' }
    }).then(function (res) {
      if (!res.ok) return null;
      return readJson(res);
    }).then(function (data) {
      if (data && data.status && data.status !== 'none') applyStatus(data);
    }).catch(function () {});
  }
})();
