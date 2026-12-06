// Two behaviours, both local: the consent banner and the data-request form.
// No network request is made by this file.
(function () {
  "use strict";

  var CONSENT_KEY = "d-agent-consent";

  function storedConsent() {
    try {
      return window.localStorage.getItem(CONSENT_KEY);
    } catch (error) {
      return null;
    }
  }

  function showBanner() {
    if (document.getElementById("consent-banner")) {
      return;
    }
    var banner = document.createElement("section");
    banner.id = "consent-banner";
    banner.setAttribute("role", "region");
    banner.setAttribute("aria-label", "Privacy notice");
    banner.innerHTML =
      "<p><strong>No cookies, no tracking.</strong> This site sets no cookies, " +
      "loads no third-party scripts, and collects nothing. It can remember your " +
      'choice in this browser with <code>localStorage</code>. ' +
      '<a href="cookies.html">Cookie policy</a> · ' +
      '<a href="privacy.html">Privacy policy</a></p>' +
      '<div class="actions">' +
      '<button type="button" data-consent="granted">Allow local storage</button>' +
      '<button type="button" class="secondary" data-consent="declined">No thanks — ask again</button>' +
      "</div>";

    banner.addEventListener("click", function (event) {
      var target = event.target;
      if (!target || !target.getAttribute) {
        return;
      }
      var choice = target.getAttribute("data-consent");
      if (!choice) {
        return;
      }
      if (choice === "granted") {
        try {
          window.localStorage.setItem(CONSENT_KEY, "granted");
        } catch (error) {
          // Storage can be blocked; the site still works.
        }
      }
      banner.remove();
    });

    var header = document.querySelector("header.site");
    document.body.insertBefore(banner, header || null);
  }

  function setupBanner() {
    if (storedConsent() === "granted") {
      return;
    }
    showBanner();
  }

  function setupForm() {
    var form = document.getElementById("data-request-form");
    if (!form) {
      return;
    }
    var errors = document.getElementById("form-errors");

    form.addEventListener("submit", function (event) {
      event.preventDefault();
      var messages = [];
      var kind = form.elements.kind.value;
      var details = form.elements.details.value.trim();
      var readPolicy = form.elements.read_policy.checked;
      var publicIssue = form.elements.public_issue.checked;

      if (details.length < 20) {
        messages.push("Describe the request in at least 20 characters.");
      }
      if (!readPolicy) {
        messages.push("Confirm that you have read the privacy policy.");
      }
      if (!publicIssue) {
        messages.push("Confirm that the request will be public on GitHub.");
      }

      if (messages.length > 0) {
        errors.textContent = messages.join(" ");
        return;
      }

      errors.textContent = "";
      var body =
        "Request type: " + kind + "\n\n" +
        details + "\n\n" +
        "Submitted through the d-agent compliance site. " +
        "The sender confirmed reading the privacy policy and that this issue is public.";
      var url =
        "https://github.com/dikaofcx/d-agent/issues/new" +
        "?labels=privacy" +
        "&title=" + encodeURIComponent("Data request: " + kind) +
        "&body=" + encodeURIComponent(body);
      window.location.assign(url);
    });
  }

  function setupNav() {
    var here = window.location.pathname.split("/").pop();
    if (!here) { here = "index.html"; }
    var links = document.querySelectorAll("nav a");
    for (var i = 0; i < links.length; i += 1) {
      if (links[i].getAttribute("href") === here) {
        links[i].setAttribute("aria-current", "page");
      }
    }
  }

  setupBanner();
  setupForm();
  setupNav();
})();
