const form = document.querySelector("form");
const button = form.querySelector("button");
const error = form.querySelector(".error");

form.addEventListener("submit", async (e) => {
  e.preventDefault();
  button.disabled = true;
  error.textContent = "";
  try {
    const res = await fetch("/api/login", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ password: form.password.value }),
    });
    if (res.ok) return location.reload();
    error.textContent = await res.json();
    form.password.select();
  } catch {
    error.textContent = "The server doesn't answer.";
  } finally {
    button.disabled = false;
  }
});
