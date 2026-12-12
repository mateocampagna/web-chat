const path = window.location.pathname;
const MAX_VISIBLE_MESSAGES = 500;

// LOGICA PAGINA LOGIN
if (path === "/" || path === "/index.html") {
    const btnLogin = document.getElementById("btn-login");
    const btnRegister = document.getElementById("btn-register");
    const nameInput = document.getElementById("name-input");
    const passwordInput = document.getElementById("password-input");
    const errorMsg = document.getElementById("error-msg");

    const showError = (text) => {
        errorMsg.innerText = text;
        errorMsg.style.display = "block";

        const hideError = () => {
            errorMsg.style.display = "none";
            nameInput.removeEventListener("input", hideError);
            passwordInput.removeEventListener("input", hideError);
        };
        nameInput.addEventListener("input", hideError);
        passwordInput.addEventListener("input", hideError);
    };

    async function authenticate(endpoint) {
        const username = nameInput.value.trim();
        const password = passwordInput.value.trim();

        if (!username || !password) {
            showError("[!] INCOMPLETE CREDENTIALS");
            return;
        }

        try {
            const response = await fetch(endpoint, {
                method: "POST",
                headers: { "Content-Type": "application/json" },
                body: JSON.stringify({ username, password })
            });

            const textData = await response.text();
            if (response.status === 429) {
                errorMsg.style.color = "#ff8478";
                errorMsg.style.borderColor = "#ff8478";
                showError(`[RATE LIMIT] ${textData || "Too many attempts. Please wait a few seconds."}`);
                return;
            }

            let data;
            try {
                data = JSON.parse(textData);
            } catch (e) {
                showError(`[FATAL] SERVER SAID: ${textData.substring(0, 40)}`);
                return;
            }

            if (response.ok) {
                if (endpoint === "/register") {
                    showError("[✓] REGISTERED SUCCESSFULLY. PLEASE LOGIN.");
                    errorMsg.style.color = "#50fa7b";
                    errorMsg.style.borderColor = "#50fa7b";
                    passwordInput.value = "";
                    return;
                }

                const username_lower = username.toLowerCase();
                sessionStorage.setItem("usuario_chat", username_lower);

                if (data.token) {
                    sessionStorage.setItem("jwt_token", data.token);
                }

                window.location.href = "/chat";
            } else {
                errorMsg.style.color = "#ff0000";
                errorMsg.style.borderColor = "#ff0000";

                showError(`[ACCESS DENIED] ${data.message}`);
                passwordInput.value = "";
                passwordInput.focus();
            }
        } catch (error) {
            showError("[FATAL] CONNECTION TO MAINFRAME LOST");
        }
    }

    if (btnLogin && btnRegister) {
        passwordInput.addEventListener("keypress", (e) => {
            if (e.key === "Enter") authenticate("/login");
        });

        btnLogin.onclick = () => authenticate("/login");
        btnRegister.onclick = () => authenticate("/register");
    }
}

// LOGICA PAGINA CHAT
if (path === "/chat") {
    const nombreUsuario = sessionStorage.getItem("usuario_chat");

    if (!nombreUsuario) {
        window.location.href = "/";
    } else {
        iniciarChat(nombreUsuario);
    }
}

function iniciarChat(usuario) {
    const headerTitle = document.getElementById("welcome-msg");
    if (headerTitle) headerTitle.innerText = `USER: ${usuario}`;

    const jwtToken = sessionStorage.getItem("jwt_token");
    if (!jwtToken) {
        window.location.href = "/";
        return;
    }

    const wsProtocol = window.location.protocol === "https:" ? "wss:" : "ws:";
    const socket = new WebSocket(
        `${wsProtocol}//${window.location.host}/ws?token=${encodeURIComponent(jwtToken)}`
    );

    const msgInput = document.getElementById("msj");
    const btnEnviar = document.getElementById("btn-enviar");
    const chatList = document.getElementById("chat-messages");
    const onlineUsersList = document.getElementById("online-users");
    const onlineCount = document.getElementById("online-count");

    const trimVisibleMessages = () => {
        while (chatList.children.length > MAX_VISIBLE_MESSAGES) {
            chatList.removeChild(chatList.firstChild);
        }
    };

    const appendSystemMessage = (text) => {
        const li = document.createElement("li");
        li.className = "system-message";
        li.textContent = `[SYSTEM] ${text}`;
        chatList.appendChild(li);
        trimVisibleMessages();
        chatList.scrollTop = chatList.scrollHeight;
    };

    const renderOnlineUsers = (users) => {
        if (!onlineUsersList) return;
        onlineUsersList.innerHTML = "";

        if (onlineCount) {
            onlineCount.textContent = `ONLINE (${users.length})`;
        }

        users.forEach((name) => {
            const li = document.createElement("li");
            li.className = "online-user-card";

            const nameSpan = document.createElement("span");
            nameSpan.className = "online-user-name";
            nameSpan.textContent = name;

            const dotSpan = document.createElement("span");
            dotSpan.className = "online-dot";
            dotSpan.setAttribute("aria-hidden", "true");

            li.appendChild(nameSpan);
            li.appendChild(dotSpan);
            onlineUsersList.appendChild(li);
        });
    };

    const enviarMensaje = () => {
        const txt = msgInput.value;
        if (!txt.trim() || socket.readyState !== WebSocket.OPEN) return;
        socket.send(JSON.stringify({ msg: txt }));
        msgInput.value = "";
    };

    btnEnviar.onclick = enviarMensaje;

    msgInput.addEventListener("keypress", (e) => {
        if (e.key === "Enter" && !e.shiftKey) {
            e.preventDefault();
            enviarMensaje();
        }
    });

    socket.onmessage = (event) => {
        let data;
        try {
            data = JSON.parse(event.data);
        } catch {
            return;
        }

        if (data.type === "presence" && Array.isArray(data.users)) {
            renderOnlineUsers(data.users);
            return;
        }

        if (data.type === "system" && typeof data.msg === "string") {
            appendSystemMessage(data.msg);
            return;
        }

        if (typeof data.msg !== "string") return;

        const li = document.createElement("li");
        const timeString = formatTimestamp(data.time);

        if (data.name === usuario) {
            li.classList.add("own-message");
        }

        const messageContent = parseMarkdown(data.msg);
        const safeName = escapeHtml(data.name || "unknown");
        const colorClass = /^user-color-[1-8]$/.test(data.color) ? data.color : "user-color-1";
        li.innerHTML = `<span class="timestamp">[${escapeHtml(timeString)}]</span> <strong class="${colorClass}">${safeName}:</strong> <div class="md-content">${messageContent}</div>`;
        chatList.appendChild(li);
        trimVisibleMessages();
        chatList.scrollTop = chatList.scrollHeight;
    };

    socket.onclose = () => {
        appendSystemMessage("Connection closed. Refresh or log in again to reconnect.");
    };
}

let katexConfigured = false;

function parseMarkdown(text) {
    if (typeof marked !== "undefined") {
        if (typeof markedKatex !== "undefined" && !katexConfigured) {
            marked.use(markedKatex({ throwOnError: false }));
            katexConfigured = true;
        }

        const html = marked.parse(text, {
            breaks: true,
            gfm: true
        });

        const clean =
            typeof DOMPurify !== "undefined" ? DOMPurify.sanitize(html) : escapeHtml(text);

        if (typeof hljs !== "undefined") {
            const div = document.createElement("div");
            div.innerHTML = clean;
            div.querySelectorAll("pre code").forEach((block) => {
                hljs.highlightElement(block);
            });
            return div.innerHTML;
        }

        return clean;
    }

    return escapeHtml(text)
        .replace(/\*\*(.*?)\*\*/g, "<strong>$1</strong>")
        .replace(/\*(.*?)\*/g, "<em>$1</em>")
        .replace(/`(.*?)`/g, "<code>$1</code>")
        .replace(/\n/g, "<br>");
}

function formatTimestamp(rawTime) {
    if (typeof rawTime === "string" && rawTime.includes("T")) {
        const parsed = new Date(rawTime);
        if (!Number.isNaN(parsed.getTime())) {
            return parsed.toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" });
        }
    }
    return rawTime || new Date().toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" });
}

function escapeHtml(text) {
    const div = document.createElement("div");
    div.textContent = text;
    return div.innerHTML;
}
