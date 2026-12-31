// Somebody leaves the RAM leaderboard.
import { leave } from "../../../lib/ram.js";
import { answer } from "./index.js";

export const onRequestPost = ({ env, request }) => answer(env, request, leave);
