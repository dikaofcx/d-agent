// One decorative canvas: the shared-loop graph beside the surface rows.
// Plain 2D canvas, no dependencies, static frame under reduced motion.
// Also wires the copy buttons; both stay local, nothing leaves the page.
(function () {
  "use strict";

  var reduce = window.matchMedia("(prefers-reduced-motion: reduce)").matches;
  var dpr = Math.min(window.devicePixelRatio || 1, 2);
  var ink = "17, 17, 17";
  var accent = "242, 101, 34";

  function fit(canvas) {
    var w = canvas.clientWidth || 320;
    var h = canvas.clientHeight || 220;
    canvas.width = Math.round(w * dpr);
    canvas.height = Math.round(h * dpr);
    var ctx = canvas.getContext("2d");
    ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
    return { ctx: ctx, w: w, h: h };
  }

  function graph(canvas) {
    var size = fit(canvas);
    var w = size.w;
    var h = size.h;
    var ctx = size.ctx;
    var nodes = 7;
    var pts = [];
    var i;
    var edges = [];

    for (i = 0; i < nodes; i += 1) {
      var a = (i / nodes) * Math.PI * 2 - Math.PI / 2;
      pts.push({
        x: w / 2 + Math.cos(a) * w * 0.32,
        y: h / 2 + Math.sin(a) * h * 0.34,
      });
    }

    for (i = 0; i < nodes; i += 1) {
      edges.push([i, (i + 1) % nodes]);
      if (i % 2 === 0) edges.push([i, (i + 3) % nodes]);
    }

    function draw(t) {
      ctx.clearRect(0, 0, w, h);

      var wash = ctx.createRadialGradient(w / 2, h / 2, 0, w / 2, h / 2, w * 0.55);
      wash.addColorStop(0, "rgba(" + ink + ", 0.035)");
      wash.addColorStop(1, "rgba(" + ink + ", 0)");
      ctx.fillStyle = wash;
      ctx.fillRect(0, 0, w, h);

      ctx.lineWidth = 1;
      ctx.strokeStyle = "rgba(" + ink + ", 0.22)";
      for (i = 0; i < edges.length; i += 1) {
        var from = pts[edges[i][0]];
        var to = pts[edges[i][1]];
        ctx.beginPath();
        ctx.moveTo(from.x, from.y);
        ctx.lineTo(to.x, to.y);
        ctx.stroke();
      }

      for (i = 0; i < edges.length; i += 1) {
        var a = pts[edges[i][0]];
        var b = pts[edges[i][1]];
        var k = (t / 2600 + i * 0.13) % 1;
        var p = k < 0.5 ? k * 2 : (1 - k) * 2;
        ctx.beginPath();
        ctx.fillStyle = "rgba(" + accent + ", 0.85)";
        ctx.arc(a.x + (b.x - a.x) * p, a.y + (b.y - a.y) * p, 1.6, 0, Math.PI * 2);
        ctx.fill();
      }

      for (i = 0; i < nodes; i += 1) {
        var pulse = reduce ? 0 : (Math.sin(t / 700 + i) + 1) / 2;
        ctx.beginPath();
        ctx.fillStyle = "rgba(" + ink + ", " + (0.05 + pulse * 0.05) + ")";
        ctx.arc(pts[i].x, pts[i].y, 10 + pulse * 3, 0, Math.PI * 2);
        ctx.fill();

        ctx.beginPath();
        ctx.fillStyle = "#ffffff";
        ctx.arc(pts[i].x, pts[i].y, 4, 0, Math.PI * 2);
        ctx.fill();
        ctx.lineWidth = 1.4;
        ctx.strokeStyle = "rgba(" + ink + ", 0.85)";
        ctx.stroke();
      }

      ctx.beginPath();
      ctx.fillStyle = "rgba(" + accent + ", 0.9)";
      ctx.arc(w / 2, h / 2, 3, 0, Math.PI * 2);
      ctx.fill();

      canvas.dataset.vizDrawn = String(nodes + edges.length);
      window.__viz = { graph: nodes + edges.length };
    }

    return { draw: draw };
  }

  function start(canvas) {
    var viz = graph(canvas);
    var raf = 0;
    var visible = true;

    function frame(t) {
      viz.draw(t || 0);
      if (!reduce && visible) raf = window.requestAnimationFrame(frame);
    }

    function resize() {
      viz = graph(canvas);
      viz.draw(reduce ? 0 : performance.now());
    }

    if ("ResizeObserver" in window) {
      new ResizeObserver(function () {
        window.cancelAnimationFrame(raf);
        resize();
        if (!reduce && visible) raf = window.requestAnimationFrame(frame);
      }).observe(canvas);
    } else {
      window.addEventListener("resize", resize);
    }

    if ("IntersectionObserver" in window) {
      new IntersectionObserver(function (entries) {
        visible = entries[0].isIntersecting;
        if (visible && !reduce) {
          window.cancelAnimationFrame(raf);
          raf = window.requestAnimationFrame(frame);
        }
      }).observe(canvas);
    }

    frame(0);
  }

  function copyText(text, button) {
    function done(ok) {
      var label = button.textContent;
      button.textContent = ok ? "copied" : "select";
      window.setTimeout(function () {
        button.textContent = label;
      }, 1600);
    }

    if (navigator.clipboard && window.isSecureContext) {
      navigator.clipboard.writeText(text).then(
        function () {
          done(true);
        },
        function () {
          done(false);
        }
      );
      return;
    }
    done(false);
  }

  function init() {
    var canvas = document.querySelector('canvas[data-viz="graph"]');
    if (canvas) start(canvas);

    var buttons = document.querySelectorAll("[data-copy]");
    for (var i = 0; i < buttons.length; i += 1) {
      buttons[i].addEventListener("click", function (event) {
        copyText(event.currentTarget.getAttribute("data-copy"), event.currentTarget);
      });
    }
  }

  if (document.readyState === "loading") {
    document.addEventListener("DOMContentLoaded", init);
  } else {
    init();
  }
})();
