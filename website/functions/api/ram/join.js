// Somebody joins the RAM leaderboard: RustCord brings Discord's answer to who they are.
import { join } from "../../../lib/ram.js";
import { answer } from "./index.js";

export const onRequestPost = ({ env, request }) => answer(env, request, join);
