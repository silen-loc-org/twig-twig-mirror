// Drag and drop on the /issues board. A card dropped on another column is moved there at
// once, and the drop is posted to the issue's `move` route. If the server refuses, the
// card goes back where it was and the status line says why. With the keyboard, Alt+Left
// and Alt+Right move the focused card one column over.
(function () {
  "use strict";

  var dragged = null;

  function board() {
    return document.querySelector(".twig-board[data-board-movable]");
  }

  function columnOf(node) {
    return node && node.closest ? node.closest(".twig-board-column") : null;
  }

  function cardsOf(column) {
    return column.querySelector(".twig-board-cards");
  }

  function setStatus(message) {
    var status = document.querySelector(".twig-board-status");
    if (status) status.textContent = message;
  }

  function bumpCount(column, by) {
    var count = column.querySelector("[data-board-count]");
    if (!count) return;
    var value = parseInt(count.textContent, 10);
    if (!isNaN(value)) count.textContent = String(Math.max(0, value + by));
  }

  function columnLabel(column) {
    var heading = column.querySelector(".twig-board-head .twig-label");
    if (!heading) return column.dataset.column;
    var copy = heading.cloneNode(true);
    var count = copy.querySelector("[data-board-count]");
    if (count) count.remove();
    return copy.textContent.trim();
  }

  function cardTitle(card) {
    var title = card.querySelector(".twig-board-card-title");
    return title ? title.textContent.trim() : "The issue";
  }

  // The reason a refused move gives: the notice in the error page, or the status text.
  function reasonFrom(response) {
    return response
      .text()
      .then(function (text) {
        var page = new DOMParser().parseFromString(text, "text/html");
        var notice = page.querySelector(".twig-notice-body");
        return notice ? notice.textContent.trim() : "";
      })
      .catch(function () {
        return "";
      })
      .then(function (reason) {
        return reason || "The issue could not be moved (" + response.status + ").";
      });
  }

  function move(card, target) {
    var source = columnOf(card);
    if (!source || !target || source === target) return;
    if (card.getAttribute("aria-busy") === "true") return;

    var parent = card.parentNode;
    var next = card.nextSibling;
    var list = cardsOf(target);
    list.insertBefore(card, list.firstChild);
    bumpCount(source, -1);
    bumpCount(target, 1);
    card.setAttribute("aria-busy", "true");
    card.classList.add("is-saving");

    function undo(reason) {
      parent.insertBefore(card, next && next.parentNode === parent ? next : null);
      bumpCount(target, -1);
      bumpCount(source, 1);
      setStatus(reason);
    }

    fetch(card.dataset.move, {
      method: "POST",
      credentials: "same-origin",
      headers: { "Content-Type": "application/x-www-form-urlencoded" },
      body: "column=" + encodeURIComponent(target.dataset.column),
    })
      .then(function (response) {
        if (response.ok) {
          setStatus(cardTitle(card) + " moved to " + columnLabel(target) + ".");
          return;
        }
        return reasonFrom(response).then(undo);
      })
      .catch(function () {
        undo("The issue could not be moved. Check your connection and try again.");
      })
      .then(function () {
        card.removeAttribute("aria-busy");
        card.classList.remove("is-saving");
        // Moving a node can drop its focus, so a keyboard move puts it back.
        if (card.dataset.keyboard) {
          delete card.dataset.keyboard;
          var focusable = card.querySelector("a");
          if (focusable) focusable.focus();
        }
      });
  }

  function clearOver(root) {
    root.querySelectorAll(".twig-board-column.is-over").forEach(function (column) {
      column.classList.remove("is-over");
    });
  }

  function init() {
    var root = board();
    if (!root || root.dataset.boardReady) return;
    root.dataset.boardReady = "true";

    root.addEventListener("dragstart", function (event) {
      var card = event.target.closest && event.target.closest(".twig-board-card[draggable]");
      if (!card || card.getAttribute("aria-busy") === "true") {
        event.preventDefault();
        return;
      }
      dragged = card;
      card.classList.add("is-dragging");
      event.dataTransfer.effectAllowed = "move";
      // Firefox starts a drag only when some data is set.
      event.dataTransfer.setData("text/plain", card.dataset.move);
    });

    root.addEventListener("dragend", function () {
      if (dragged) dragged.classList.remove("is-dragging");
      dragged = null;
      clearOver(root);
    });

    root.addEventListener("dragover", function (event) {
      var column = columnOf(event.target);
      if (!dragged || !column || column === columnOf(dragged)) return;
      event.preventDefault();
      event.dataTransfer.dropEffect = "move";
      if (!column.classList.contains("is-over")) {
        clearOver(root);
        column.classList.add("is-over");
      }
    });

    root.addEventListener("dragleave", function (event) {
      var column = columnOf(event.target);
      if (column && !column.contains(event.relatedTarget)) {
        column.classList.remove("is-over");
      }
    });

    root.addEventListener("drop", function (event) {
      var column = columnOf(event.target);
      if (!dragged || !column) return;
      event.preventDefault();
      var card = dragged;
      clearOver(root);
      move(card, column);
    });

    root.addEventListener("keydown", function (event) {
      if (!event.altKey || (event.key !== "ArrowLeft" && event.key !== "ArrowRight")) return;
      var card = event.target.closest && event.target.closest(".twig-board-card[draggable]");
      if (!card) return;
      var columns = Array.prototype.slice.call(root.querySelectorAll(".twig-board-column"));
      var at = columns.indexOf(columnOf(card));
      var target = columns[at + (event.key === "ArrowLeft" ? -1 : 1)];
      if (!target) return;
      event.preventDefault();
      card.dataset.keyboard = "true";
      move(card, target);
      var focusable = card.querySelector("a");
      if (focusable) focusable.focus();
    });
  }

  if (document.readyState === "loading") {
    document.addEventListener("DOMContentLoaded", init);
  } else {
    init();
  }
})();
