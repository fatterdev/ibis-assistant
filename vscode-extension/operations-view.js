"use strict";

/**
 * WQ-15 — Operations panel.
 *
 * The wide surface: filters, the full event table and the detail on demand.
 * It lives in the bottom panel by default (`ibis.operations`, webview view) and
 * can be opened as an editor tab with `ibis.operations.openInEditor`. Both
 * hosts share the same renderer bundle in `operations` mode and the same state
 * pushed by the extension host.
 */

const vscode = require("vscode");
const { webviewHtml } = require("./webview-html");

const VIEW_ID = "ibis.operations";
const PANEL_VIEW_TYPE = "ibis.operations.editor";
const MODE = "operations";

class OperationsViewProvider {
  /**
   * @param {vscode.Uri} extensionUri
   * @param {{ onAction: (message: any) => Promise<void> | void, onVisibility?: (visible: boolean) => void }} api
   */
  constructor(extensionUri, api) {
    this.extensionUri = extensionUri;
    this.api = api;
    /** @type {vscode.WebviewView | undefined} */
    this.view = undefined;
    /** @type {vscode.WebviewPanel | undefined} */
    this.panel = undefined;
    this.state = {};
    this.ready = false;
    this.viewVisible = false;
  }

  /** Whether the panel view or the editor tab is visible. */
  get visible() {
    return Boolean(
      (this.view && this.view.visible) || (this.panel && this.panel.visible),
    );
  }

  /** @param {vscode.WebviewView} webviewView */
  resolveWebviewView(webviewView) {
    this.view = webviewView;
    this.configure(webviewView.webview);
    webviewView.webview.html = webviewHtml(this.extensionUri, webviewView.webview, {
      title: "Ibis Operations",
    });
    webviewView.webview.onDidReceiveMessage((message) => {
      if (message && message.type === "ready") {
        this.push();
        return;
      }
      Promise.resolve(this.api.onAction(message)).catch(() => {});
    });
    webviewView.onDidChangeVisibility(() => {
      this.viewVisible = webviewView.visible;
      if (this.viewVisible) this.push();
      this.notifyVisibility();
    });
    this.viewVisible = webviewView.visible;
    this.ready = true;
    this.push();
    this.notifyVisibility();
  }

  /** Opens (or reveals) the Operations panel as an editor tab. */
  openInEditor() {
    if (this.panel) {
      this.panel.reveal(vscode.ViewColumn.Active);
      this.notifyVisibility();
      return;
    }
    const panel = vscode.window.createWebviewPanel(
      PANEL_VIEW_TYPE,
      "Ibis Operations",
      vscode.ViewColumn.Active,
      {
        enableScripts: true,
        retainContextWhenHidden: true,
        localResourceRoots: [vscode.Uri.joinPath(this.extensionUri, "media")],
      },
    );
    this.panel = panel;
    this.configure(panel.webview);
    panel.webview.html = webviewHtml(this.extensionUri, panel.webview, {
      title: "Ibis Operations",
    });
    panel.webview.onDidReceiveMessage((message) => {
      if (message && message.type === "ready") {
        this.push();
        return;
      }
      Promise.resolve(this.api.onAction(message)).catch(() => {});
    });
    panel.onDidChangeViewState(() => {
      if (panel.visible) this.push();
      this.notifyVisibility();
    });
    panel.onDidDispose(() => {
      this.panel = undefined;
      this.notifyVisibility();
    });
    this.push();
    this.notifyVisibility();
  }

  /** Focuses the bottom-panel view (creates it on first open). */
  async open() {
    try {
      await vscode.commands.executeCommand("workbench.view.extension.ibisPanel");
    } catch {
      /* panel container command missing on portable builds */
    }
    try {
      await vscode.commands.executeCommand("ibis.operations.focus");
    } catch {
      /* the view may not be resolved yet */
    }
  }

  /** @param {vscode.Webview} webview */
  configure(webview) {
    webview.options = {
      enableScripts: true,
      localResourceRoots: [vscode.Uri.joinPath(this.extensionUri, "media")],
    };
  }

  /** @param {Record<string, any>} state */
  update(state) {
    this.state = state;
    this.push();
  }

  /** @param {Record<string, any>} message */
  notify(message) {
    if (this.view) this.view.webview.postMessage(message);
    if (this.panel) this.panel.webview.postMessage(message);
  }

  push() {
    if (!this.state) return;
    const state = { ...this.state, view: MODE };
    if (this.view && this.ready) {
      this.view.webview.postMessage({ type: "state", state });
    }
    if (this.panel) {
      this.panel.webview.postMessage({ type: "state", state });
    }
  }

  notifyVisibility() {
    if (this.api.onVisibility) this.api.onVisibility(this.visible);
  }
}

/**
 * @param {vscode.ExtensionContext} context
 * @param {{ onAction: (message: any) => Promise<void> | void, onVisibility?: (visible: boolean) => void }} api
 * @returns {OperationsViewProvider}
 */
function registerOperationsView(context, api) {
  const provider = new OperationsViewProvider(context.extensionUri, api);
  context.subscriptions.push(
    vscode.window.registerWebviewViewProvider(VIEW_ID, provider, {
      webviewOptions: { retainContextWhenHidden: true },
    }),
  );
  return provider;
}

module.exports = {
  registerOperationsView,
  OperationsViewProvider,
  VIEW_ID,
  PANEL_VIEW_TYPE,
};

