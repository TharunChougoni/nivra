// Browser entry: styles, then the workspace. Tests import ./main directly.
import "./styles/app.css";
import { mountApp } from "./main";

mountApp(document, window);
