document.addEventListener("change", (event) => {
    if (event.target.matches("#theme-control")) {
        changeTheme(event.target.value);
    }
});

function changeTheme(value) {
    if (value == "system") {
        document.documentElement.dataset.appliedMode = "default";
        document.documentElement.dataset.theme = undefined;
        localStorage.clear("color-theme");
    } else {
        document.documentElement.dataset.appliedMode = "set"
        document.documentElement.dataset.theme = value;
        localStorage.setItem("color-theme", value);
    }
}

document.addEventListener("htmx:after:process", (event) => {
    const select = event.target.querySelector?.("#theme-control");

    if (select) {
        let colorTheme = localStorage.getItem('color-theme') ?? "system";
        select.value = colorTheme;
    }
});
