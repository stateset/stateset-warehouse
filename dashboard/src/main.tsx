import React from "react";
import { createRoot } from "react-dom/client";
import Authentication from "./Auth";
import ErrorBoundary from "./ErrorBoundary";
import "./styles.css";
import "./Platform.css";
createRoot(document.getElementById("root")!).render(
  <React.StrictMode>
    <ErrorBoundary>
      <Authentication />
    </ErrorBoundary>
  </React.StrictMode>,
);
