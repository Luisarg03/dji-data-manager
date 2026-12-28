import { mount } from "svelte";
import "@fontsource-variable/instrument-sans";
import "@fontsource-variable/fraunces";
import "./app.css";
import App from "./App.svelte";

const target = document.getElementById("app");
if (!target) {
  throw new Error("no se encontró #app");
}

mount(App, { target });
