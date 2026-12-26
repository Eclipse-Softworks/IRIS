// Writes the TorchScript models that tests/ml_libraries.rs loads, with LibTorch
// itself: no Python needed. The test compiles and runs this once.
#include <torch/script.h>
#include <string>

// A weight that training may change.
static torch::Tensor weight(std::vector<float> values, std::vector<int64_t> shape) {
    return torch::tensor(values).view(shape).clone().set_requires_grad(true);
}

int main(int argc, char** argv) {
    if (argc != 2) return 2;
    const std::string dir = argv[1];

    // Two layers with weights the IRIS side knows, for training step by step.
    torch::jit::Module net("Net");
    net.register_parameter("w1", weight({0.5f, -0.25f, 0.75f, -0.5f, 1.0f, 0.25f}, {2, 3}), false);
    net.register_parameter("b1", weight({0.1f, -0.1f, 0.2f}, {3}), false);
    net.register_parameter("w2", weight({1.0f, -0.75f, 0.5f}, {3, 1}), false);
    net.register_parameter("b2", weight({0.05f}, {1}), false);
    net.define(R"(
def forward(self, x):
    h = torch.tanh(torch.matmul(x, self.w1) + self.b1)
    return torch.matmul(h, self.w2) + self.b2
)");
    net.save(dir + "/net.pt");

    // Dropout drops half of the values while training and none otherwise. Saved
    // in training mode, as a script that stops in the middle of training does.
    torch::jit::Module drop("Drop");
    drop.register_attribute("training", c10::BoolType::get(), true);
    drop.register_parameter("w", weight({1.0f}, {1}), false);
    drop.define(R"(
def forward(self, x):
    return torch.dropout(x * self.w, 0.5, self.training)
)");
    drop.train();
    drop.save(dir + "/dropout.pt");

    // Two inputs that cannot be exchanged, and results of several kinds: a
    // number type of its own, a view that is not stored row by row, one number.
    torch::jit::Module mixed("Mixed");
    mixed.define(R"(
def forward(self, a, b):
    return a - 2 * b, torch.argmax(a, 1), a.t(), torch.sum(a)
)");
    mixed.save(dir + "/mixed.pt");
    return 0;
}
