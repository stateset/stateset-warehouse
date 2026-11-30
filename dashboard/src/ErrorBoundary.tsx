import { Component, type ErrorInfo, type ReactNode } from "react";

type Props = { children: ReactNode };
type State = { error: Error | null };

export default class ErrorBoundary extends Component<Props, State> {
  state: State = { error: null };

  static getDerivedStateFromError(error: Error): State {
    return { error };
  }

  componentDidCatch(error: Error, info: ErrorInfo) {
    console.error("Dashboard render error:", error, info.componentStack);
  }

  render() {
    if (!this.state.error) return this.props.children;
    return (
      <main
        style={{
          maxWidth: 520,
          margin: "4rem auto",
          padding: "2rem",
          border: "1px solid var(--border, #d4d4d8)",
          borderRadius: 12,
          fontFamily: "system-ui, sans-serif",
        }}
      >
        <h1 style={{ marginTop: 0 }}>Workspace encountered an error</h1>
        <p role="alert">
          {this.state.error.message ||
            "An unexpected UI error occurred. No unsaved command was submitted."}
        </p>
        <p>
          Any pending command recovery journal in browser storage is preserved.
        </p>
        <button
          type="button"
          className="btn"
          onClick={() => window.location.reload()}
        >
          Reload workspace
        </button>
      </main>
    );
  }
}
